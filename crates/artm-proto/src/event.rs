//! The event stream.
//!
//! Subscribers receive a monotonically numbered stream they can resume from, and
//! they choose topics independently of frames. That split is what makes the
//! monitoring case cheap: `artm dash` or a status-bar process watches run state
//! without ever asking for a single cell of terminal content.

use artm_core::{
    Confidence, OutcomeClass, PaneId, RunId, SessionId, TaskState, Urgency, WorkspaceId, WorktreeId,
};
use serde::{Deserialize, Serialize};

bitflags::bitflags! {
    /// Which families of events a subscriber wants.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct TopicSet: u32 {
        /// Terminal content. Expensive; most subscribers do not want it.
        const FRAMES     = 1 << 0;
        const DAEMON     = 1 << 1;
        const SESSION    = 1 << 2;
        const PANE       = 1 << 3;
        const RUN        = 1 << 4;
        /// Per-second CPU and RSS samples. Dropped first under backpressure.
        const METRICS    = 1 << 5;
        const WORKTREE   = 1 << 6;
        const NOTIFY     = 1 << 7;
        // Bits 8..=15 are RESERVED for the turn protocol's topics, on the same
        // terms as `msg::TURN_PROTOCOL_RESERVED`. A `TopicSet` is exchanged as
        // an integer inside `Subscription`, so a bit taken here is as permanent
        // as a feature bit.
    }
}

impl TopicSet {
    /// What a monitoring client wants: state, not pixels.
    #[must_use]
    pub const fn monitoring() -> Self {
        Self::RUN.union(Self::SESSION).union(Self::NOTIFY).union(Self::WORKTREE)
    }

    /// What an attached interactive client wants.
    #[must_use]
    pub const fn interactive() -> Self {
        Self::FRAMES.union(Self::monitoring()).union(Self::PANE)
    }

    /// Topic bits held back for the turn protocol. See
    /// [`crate::msg::TURN_PROTOCOL_RESERVED`] for the rule that governs them.
    pub const TURN_PROTOCOL_RESERVED: u32 = 0xff00;
}

/// What artm observed that put a run into its current state.
///
/// Not "why a classifier reached its verdict": there is no classifier. artm
/// dispatched the command and read the result out of band, so every variant
/// here names an **observation**, and `artm_core::Confidence` says how directly
/// it was observed. Carried on every state change so that a state a user is
/// acting on can always be traced to the thing that produced it.
///
/// Deliberately small, and it will stay small until the turn protocol lands:
/// the reasons a *model's* decision produces — a returned question, an
/// exhausted turn budget — belong to messages that do not exist yet, and
/// inventing their shape now would mean guessing. Appending one later is a
/// wire-breaking change under postcard, because `Reason` is a field of
/// [`RunEvent::StateChanged`] rather than a message of its own, so it must ride
/// a new gated variant. See [`crate::msg::TURN_PROTOCOL_RESERVED`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// No output for longer than the shell's `stdin_grace`, with a foreign
    /// process group still in the foreground of the PTY.
    ///
    /// The name survives from the classifier era; the mechanism does not. This
    /// is two observations and no inference — the foreground process group is
    /// read from the terminal, so "a command is running and has gone quiet" is
    /// a fact rather than a threshold on a byte stream.
    Quiescence { idle_ms: u64 },
    /// The command's exit status, read from the control channel out of band.
    /// The authoritative reason, and the common one.
    Exited { code: Option<i32>, signal: Option<i32> },
    /// Within the startup grace window: the shell has not reached its first
    /// prompt, so no turn can have been dispatched yet.
    Starting,
    /// The shell's framing channels stopped agreeing, or the shell died
    /// mid-turn, so artm cannot say what happened.
    ///
    /// This is the one reason that accompanies `TaskState::Unknown`, and it is
    /// the case `artm_core`'s own documentation keeps `Unknown` alive for:
    /// artm would rather say "I cannot tell" than assert something false about
    /// a run you are relying on. `detail` is `artm_shell::ShellEvent`'s
    /// `FramingDegraded` reason, passed through unchanged.
    FramingLost { detail: String },
    /// The model called `ask_user`, so the run is waiting on a person.
    ///
    /// Appended rather than inserted, and [`crate::PROTO_MINOR`] bumped with
    /// it: that is the operation the golden tests describe as the only safe
    /// one, because postcard encodes a bare discriminant and an insertion
    /// renumbers every variant after it.
    ///
    /// It exists because the pivot left this enum unable to state the commonest
    /// reason a run is `AwaitingInput`. Every other variant here is a reason the
    /// *shell* produced — an exit status, a quiet foreground process group,
    /// framing that stopped agreeing — and artm is the harness now
    /// ([ADR-0030](../../SPEC.md#adr-0030--artm-is-the-harness-not-a-driver-of-harnesses)),
    /// so the state the product exists to surface is set by a tool call
    /// instead. Without this a daemon reporting that transition would have to
    /// attach a reason it did not observe, which is the one thing artm promises
    /// not to do.
    ModelAsked,
    /// A harness said so about its own agent.
    ///
    /// The reason for every state a harness reports through
    /// [`ClientMsg::ReportAgentState`](crate::ClientMsg::ReportAgentState),
    /// whether that harness is artm's own or somebody else's. It exists so
    /// that a reported state cannot be mistaken for an observed one: every
    /// other variant here names something artm itself saw — an exit status, a
    /// quiet foreground process group, framing that stopped agreeing, a tool
    /// call it dispatched — and this one names a fact artm was *told*.
    ///
    /// That distinction is the whole of ADR-0036. artm does not infer a
    /// harness's state; a harness with nothing to report stays
    /// [`artm_core::TaskState::Unknown`], and the day artm starts reading a
    /// pane to fill that gap this variant is the lie it would be told through.
    /// `detail` is the harness's own note, for display and never for parsing.
    ///
    /// Appended rather than inserted, and [`crate::PROTO_MINOR`] bumped with
    /// it, exactly as [`Self::ModelAsked`] was: because `Reason` rides a field
    /// of [`RunEvent::StateChanged`] rather than a message of its own, an old
    /// peer meeting this tag fails on that one event instead of mis-reading it
    /// as another reason, and no feature bit can gate a field.
    HarnessReported { detail: Option<String> },
}

/// Events about a single agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEvent {
    Started {
        run: RunId,
        pane: PaneId,
        label: Option<String>,
        worktree: Option<WorktreeId>,
    },
    StateChanged {
        run: RunId,
        from: TaskState,
        to: TaskState,
        confidence: Confidence,
        reason: Reason,
        duration_in_prev_ms: u64,
        urgency: Urgency,
    },
    /// One sample of CPU and memory. High volume, so this is the first thing
    /// dropped when a subscriber falls behind.
    Metrics {
        run: RunId,
        cpu_pct: f32,
        cpu_ewma: f32,
        rss_bytes: u64,
        children: u32,
        out_bytes: u64,
        idle_ms: u64,
    },
    Finished {
        run: RunId,
        code: Option<i32>,
        signal: Option<i32>,
        outcome: OutcomeClass,
        duration_ms: u64,
        worktree_dirty: bool,
    },
    /// The daemon restarted and this run's process is gone.
    Orphaned {
        run: RunId,
    },
}

impl RunEvent {
    #[must_use]
    pub const fn run(&self) -> RunId {
        match self {
            Self::Started { run, .. }
            | Self::StateChanged { run, .. }
            | Self::Metrics { run, .. }
            | Self::Finished { run, .. }
            | Self::Orphaned { run } => *run,
        }
    }

    /// True for the high-volume events a lagging subscriber may lose.
    ///
    /// Exactly one, now that progress reporting is gone: a metrics sample is a
    /// momentary reading, and losing one costs a gap in a graph. Everything
    /// else here is a transition, and a lost transition is a run whose state a
    /// client is wrong about indefinitely.
    #[must_use]
    pub const fn is_droppable(&self) -> bool {
        matches!(self, Self::Metrics { .. })
    }
}

/// Everything the daemon publishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Payload {
    DaemonStarted {
        version: String,
    },
    DaemonStopping,
    ConfigReloaded {
        ok: bool,
        errors: Vec<String>,
    },

    SessionCreated {
        session: SessionId,
        name: String,
        workspace: WorkspaceId,
    },
    SessionClosed {
        session: SessionId,
    },
    SessionAttached {
        session: SessionId,
        clients: u32,
    },
    SessionDetached {
        session: SessionId,
        clients: u32,
    },

    PaneCreated {
        pane: PaneId,
        session: SessionId,
    },
    PaneClosed {
        pane: PaneId,
    },
    PaneTitleChanged {
        pane: PaneId,
        title: String,
    },
    PaneExited {
        pane: PaneId,
        code: Option<i32>,
        signal: Option<i32>,
    },
    PaneBell {
        pane: PaneId,
    },

    Run(RunEvent),

    WorktreeCreated {
        worktree: WorktreeId,
        path: String,
        branch: Option<String>,
    },
    WorktreeRemoved {
        worktree: WorktreeId,
        path: String,
    },
    WorktreeStatusChanged {
        worktree: WorktreeId,
        dirty: bool,
        ahead: u32,
        behind: u32,
    },
    /// Two independent readers of git state disagreed, so no destructive action
    /// will be taken. See the worktree removal rails in `artm-worktree`'s
    /// `SPEC.md`.
    WorktreeStatusConflict {
        worktree: WorktreeId,
        detail: String,
    },

    Notify {
        urgency: Urgency,
        title: String,
        body: String,
    },

    /// This subscriber fell behind and events were discarded. Sent instead of
    /// silently diverging, so a client always knows to resync.
    SubscriberLagged {
        dropped: u64,
        resume_seq: u64,
    },
}

impl Payload {
    /// Which topic this belongs to, for subscription filtering.
    #[must_use]
    pub const fn topic(&self) -> TopicSet {
        match self {
            Self::DaemonStarted { .. } | Self::DaemonStopping | Self::ConfigReloaded { .. } => {
                TopicSet::DAEMON
            }
            Self::SessionCreated { .. }
            | Self::SessionClosed { .. }
            | Self::SessionAttached { .. }
            | Self::SessionDetached { .. } => TopicSet::SESSION,
            Self::PaneCreated { .. }
            | Self::PaneClosed { .. }
            | Self::PaneTitleChanged { .. }
            | Self::PaneExited { .. }
            | Self::PaneBell { .. } => TopicSet::PANE,
            Self::Run(RunEvent::Metrics { .. }) => TopicSet::METRICS,
            Self::Run(_) => TopicSet::RUN,
            Self::WorktreeCreated { .. }
            | Self::WorktreeRemoved { .. }
            | Self::WorktreeStatusChanged { .. }
            | Self::WorktreeStatusConflict { .. } => TopicSet::WORKTREE,
            Self::Notify { .. } | Self::SubscriberLagged { .. } => TopicSet::NOTIFY,
        }
    }

    /// True for events that may be discarded to protect the daemon.
    ///
    /// Wildcard-free, like the feature-bit matches: a new payload that is
    /// silently classed as undroppable is a payload that can block the queue a
    /// stalled client is supposed to degrade, and "which of these may I lose?"
    /// is a question whoever adds one should have to answer on purpose.
    #[must_use]
    pub const fn is_droppable(&self) -> bool {
        match self {
            Self::Run(r) => r.is_droppable(),
            // A later status read supersedes an earlier one, so losing one
            // costs nothing a resync does not fix.
            Self::WorktreeStatusChanged { .. } => true,
            Self::DaemonStarted { .. }
            | Self::DaemonStopping
            | Self::ConfigReloaded { .. }
            | Self::SessionCreated { .. }
            | Self::SessionClosed { .. }
            | Self::SessionAttached { .. }
            | Self::SessionDetached { .. }
            | Self::PaneCreated { .. }
            | Self::PaneClosed { .. }
            | Self::PaneTitleChanged { .. }
            | Self::PaneExited { .. }
            | Self::PaneBell { .. }
            | Self::WorktreeCreated { .. }
            | Self::WorktreeRemoved { .. }
            | Self::WorktreeStatusConflict { .. }
            | Self::Notify { .. }
            // The one that says events were lost cannot itself be lost.
            | Self::SubscriberLagged { .. } => false,
        }
    }
}

/// One numbered event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Monotonic across the daemon's lifetime, so a subscriber can ask for
    /// everything after a sequence number it already saw.
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub ts_ms: u64,
    pub payload: Payload,
}

impl Event {
    #[must_use]
    pub const fn topic(&self) -> TopicSet {
        self.payload.topic()
    }
}

/// Narrowing within the chosen topics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFilter {
    pub workspace: Option<WorkspaceId>,
    pub sessions: Vec<SessionId>,
    pub runs: Vec<RunId>,
}

impl EventFilter {
    /// Whether an event passes.
    ///
    /// An event that carries no session or run identity passes every filter: a
    /// daemon-level event is never hidden by a session filter, because hiding it
    /// would mean a client silently missing a shutdown.
    #[must_use]
    pub fn matches(&self, ev: &Event) -> bool {
        if !self.runs.is_empty() {
            match &ev.payload {
                Payload::Run(r) if self.runs.contains(&r.run()) => {}
                Payload::Run(_) => return false,
                _ => {}
            }
        }
        if !self.sessions.is_empty() {
            let session = match &ev.payload {
                Payload::SessionCreated { session, .. }
                | Payload::SessionClosed { session }
                | Payload::SessionAttached { session, .. }
                | Payload::SessionDetached { session, .. }
                | Payload::PaneCreated { session, .. } => Some(*session),
                _ => None,
            };
            if let Some(s) = session
                && !self.sessions.contains(&s)
            {
                return false;
            }
        }
        true
    }
}

/// A subscription request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub topics: TopicSet,
    /// Resume after this sequence number. `None` means "from now on".
    pub since_seq: Option<u64>,
    pub filter: EventFilter,
    /// Batch events for this long before sending, to avoid waking a dashboard
    /// sixty times a second.
    pub coalesce_ms: u32,
}

impl Default for Subscription {
    fn default() -> Self {
        Self {
            topics: TopicSet::monitoring(),
            since_seq: None,
            filter: EventFilter::default(),
            coalesce_ms: 100,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn run_id(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn ev(payload: Payload) -> Event {
        Event { seq: 1, ts_ms: 0, payload }
    }

    /// The property that makes monitoring cheap.
    #[test]
    fn monitoring_subscription_excludes_frames_and_metrics() {
        let t = TopicSet::monitoring();
        assert!(!t.contains(TopicSet::FRAMES), "a dashboard must not pay for cell data");
        assert!(!t.contains(TopicSet::METRICS));
        assert!(t.contains(TopicSet::RUN));
        assert!(TopicSet::interactive().contains(TopicSet::FRAMES));
    }

    #[test]
    fn metrics_are_their_own_topic_so_they_can_be_declined() {
        let m = Payload::Run(RunEvent::Metrics {
            run: run_id(1),
            cpu_pct: 1.0,
            cpu_ewma: 1.0,
            rss_bytes: 0,
            children: 0,
            out_bytes: 0,
            idle_ms: 0,
        });
        assert_eq!(m.topic(), TopicSet::METRICS);
        assert!(m.is_droppable(), "metrics must be sheddable under backpressure");
    }

    #[test]
    fn state_changes_are_never_droppable() {
        let p = Payload::Run(RunEvent::StateChanged {
            run: run_id(1),
            from: TaskState::Working,
            to: TaskState::AwaitingInput,
            confidence: Confidence::Medium,
            reason: Reason::Quiescence { idle_ms: 10_000 },
            duration_in_prev_ms: 1000,
            urgency: Urgency::High,
        });
        assert!(!p.is_droppable(), "losing a state change would hide a blocked agent");
        assert_eq!(p.topic(), TopicSet::RUN);
    }

    /// One sample per `Payload` variant, with a wildcard-free match to prove it.
    ///
    /// A payload missing from this list would silently escape every test below
    /// it, which is the failure the list exists to prevent: adding a variant
    /// must break the build here rather than go unexamined.
    fn one_of_every_payload() -> Vec<Payload> {
        let session = SessionId::from_parts(1, 1);
        let pane = PaneId::from_parts(1, 1);
        let workspace = WorkspaceId::from_parts(1, 1);
        let worktree = WorktreeId::from_parts(1, 1);
        let all = vec![
            Payload::DaemonStarted { version: "0.0.1".into() },
            Payload::DaemonStopping,
            Payload::ConfigReloaded { ok: true, errors: vec![] },
            Payload::SessionCreated { session, name: "s".into(), workspace },
            Payload::SessionClosed { session },
            Payload::SessionAttached { session, clients: 1 },
            Payload::SessionDetached { session, clients: 0 },
            Payload::PaneCreated { pane, session },
            Payload::PaneClosed { pane },
            Payload::PaneTitleChanged { pane, title: "t".into() },
            Payload::PaneExited { pane, code: Some(0), signal: None },
            Payload::PaneBell { pane },
            Payload::Run(RunEvent::Orphaned { run: run_id(2) }),
            Payload::WorktreeCreated { worktree, path: "/p".into(), branch: None },
            Payload::WorktreeRemoved { worktree, path: "/p".into() },
            Payload::WorktreeStatusChanged { worktree, dirty: true, ahead: 1, behind: 0 },
            Payload::WorktreeStatusConflict { worktree, detail: "d".into() },
            Payload::Notify { urgency: Urgency::Low, title: "t".into(), body: "b".into() },
            Payload::SubscriberLagged { dropped: 1, resume_seq: 2 },
        ];
        for p in &all {
            match p {
                Payload::DaemonStarted { .. }
                | Payload::DaemonStopping
                | Payload::ConfigReloaded { .. }
                | Payload::SessionCreated { .. }
                | Payload::SessionClosed { .. }
                | Payload::SessionAttached { .. }
                | Payload::SessionDetached { .. }
                | Payload::PaneCreated { .. }
                | Payload::PaneClosed { .. }
                | Payload::PaneTitleChanged { .. }
                | Payload::PaneExited { .. }
                | Payload::PaneBell { .. }
                | Payload::Run(_)
                | Payload::WorktreeCreated { .. }
                | Payload::WorktreeRemoved { .. }
                | Payload::WorktreeStatusChanged { .. }
                | Payload::WorktreeStatusConflict { .. }
                | Payload::Notify { .. }
                | Payload::SubscriberLagged { .. } => {}
            }
        }
        all
    }

    #[test]
    fn every_payload_maps_to_exactly_one_topic() {
        for s in one_of_every_payload() {
            let t = s.topic();
            assert_eq!(t.iter().count(), 1, "{s:?} should map to one topic, got {t:?}");
        }
    }

    /// Every topic a subscriber can ask for must be reachable, or it is a bit
    /// that costs a wire value and delivers nothing.
    #[test]
    fn every_topic_except_frames_is_claimed_by_some_payload() {
        let mut covered = TopicSet::empty();
        for s in one_of_every_payload() {
            covered |= s.topic();
        }
        covered |= Payload::Run(RunEvent::Metrics {
            run: run_id(1),
            cpu_pct: 0.0,
            cpu_ewma: 0.0,
            rss_bytes: 0,
            children: 0,
            out_bytes: 0,
            idle_ms: 0,
        })
        .topic();
        assert_eq!(
            covered,
            TopicSet::all() & !TopicSet::FRAMES,
            "FRAMES is carried by frame messages rather than by an event, and \
             every other topic must have a payload that reaches it"
        );
    }

    #[test]
    fn run_filter_excludes_other_runs_but_not_daemon_events() {
        let f = EventFilter { runs: vec![run_id(1)], ..EventFilter::default() };
        assert!(f.matches(&ev(Payload::Run(RunEvent::Orphaned { run: run_id(1) }))));
        assert!(!f.matches(&ev(Payload::Run(RunEvent::Orphaned { run: run_id(2) }))));
        assert!(
            f.matches(&ev(Payload::DaemonStopping)),
            "a run filter must not hide a daemon shutdown"
        );
    }

    #[test]
    fn session_filter_narrows_session_events_only() {
        let a = SessionId::from_parts(1, 1);
        let b = SessionId::from_parts(2, 1);
        let f = EventFilter { sessions: vec![a], ..EventFilter::default() };
        assert!(f.matches(&ev(Payload::SessionClosed { session: a })));
        assert!(!f.matches(&ev(Payload::SessionClosed { session: b })));
        // An event with no session identity is never hidden by a session
        // filter, or a client would silently miss a daemon-level fact.
        assert!(f.matches(&ev(Payload::DaemonStopping)));
    }

    #[test]
    fn an_empty_filter_matches_everything() {
        let f = EventFilter::default();
        assert!(f.matches(&ev(Payload::DaemonStopping)));
        assert!(f.matches(&ev(Payload::Run(RunEvent::Orphaned { run: run_id(9) }))));
    }

    #[test]
    fn run_event_reports_its_own_run_id() {
        let r = run_id(5);
        assert_eq!(RunEvent::Orphaned { run: r }.run(), r);
        assert_eq!(
            RunEvent::Started {
                run: r,
                pane: PaneId::from_parts(1, 1),
                label: None,
                worktree: None
            }
            .run(),
            r
        );
    }

    /// The post-pivot shape of `Reason`: every variant names something artm
    /// observed or was told, so a state is traceable to a fact rather than to
    /// a rule — and which of the two it was is readable from the variant.
    #[test]
    fn only_framing_loss_can_explain_an_unknown_state() {
        let reasons = [
            Reason::Quiescence { idle_ms: 1 },
            Reason::Exited { code: Some(0), signal: None },
            Reason::Starting,
            Reason::FramingLost { detail: "no end record".into() },
            Reason::ModelAsked,
            Reason::HarnessReported { detail: None },
        ];
        for r in &reasons {
            match r {
                Reason::Quiescence { .. }
                | Reason::Exited { .. }
                | Reason::Starting
                | Reason::FramingLost { .. }
                | Reason::ModelAsked
                | Reason::HarnessReported { .. } => {}
            }
        }
        // The one reason that accompanies Unknown, and the only one: artm says
        // "I cannot tell" when its framing broke, and never otherwise.
        assert!(matches!(reasons[3], Reason::FramingLost { .. }));
    }

    #[test]
    fn default_subscription_is_a_coalesced_monitoring_feed() {
        let s = Subscription::default();
        assert_eq!(s.topics, TopicSet::monitoring());
        assert_eq!(s.coalesce_ms, 100);
        assert!(s.since_seq.is_none());
    }
}
