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
        const HARNESS    = 1 << 6;
        const MCP        = 1 << 7;
        const WORKTREE   = 1 << 8;
        const CACHE      = 1 << 9;
        const NOTIFY     = 1 << 10;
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
}

/// Why a classifier reached its verdict.
///
/// Carried on every state change so `artm debug classify` can explain the
/// decision, and so a user whose regex is misfiring can see which rule did it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A named harness rule matched, with the text it matched on.
    Rule { name: String, priority: i32, matched: String },
    /// Quiet for longer than `idle_after_ms`.
    Quiescence { idle_ms: u64 },
    /// Quiet, but CPU says otherwise.
    CpuBusy { cpu_ewma: f32 },
    /// The child was reaped.
    Exited { code: Option<i32>, signal: Option<i32> },
    /// A required MCP server is not running.
    McpUnavailable { server: String },
    /// Rules are contradicting each other; see [`RunEvent::StateFlapping`].
    Flapping { transitions: u32 },
    /// Within the startup grace window.
    Starting,
}

/// Events about a single agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEvent {
    Started {
        run: RunId,
        pane: PaneId,
        harness: String,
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
    Progress {
        run: RunId,
        current: u64,
        total: Option<u64>,
        text: String,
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
    Orphaned { run: RunId },
    /// More transitions than the flap guard allows, so the state has been latched
    /// to `Unknown`. The competing rule names are the actionable part: they tell
    /// the user which of their regexes to fix.
    StateFlapping { run: RunId, transitions: u32, rules: Vec<String> },
}

impl RunEvent {
    #[must_use]
    pub const fn run(&self) -> RunId {
        match self {
            Self::Started { run, .. }
            | Self::StateChanged { run, .. }
            | Self::Progress { run, .. }
            | Self::Metrics { run, .. }
            | Self::Finished { run, .. }
            | Self::Orphaned { run }
            | Self::StateFlapping { run, .. } => *run,
        }
    }

    /// True for the high-volume events a lagging subscriber may lose.
    #[must_use]
    pub const fn is_droppable(&self) -> bool {
        matches!(self, Self::Metrics { .. } | Self::Progress { .. })
    }
}

/// Everything the daemon publishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Payload {
    DaemonStarted { version: String },
    DaemonStopping,
    ConfigReloaded { ok: bool, errors: Vec<String> },

    SessionCreated { session: SessionId, name: String, workspace: WorkspaceId },
    SessionClosed { session: SessionId },
    SessionAttached { session: SessionId, clients: u32 },
    SessionDetached { session: SessionId, clients: u32 },

    PaneCreated { pane: PaneId, session: SessionId },
    PaneClosed { pane: PaneId },
    PaneTitleChanged { pane: PaneId, title: String },
    PaneExited { pane: PaneId, code: Option<i32>, signal: Option<i32> },
    PaneBell { pane: PaneId },

    Run(RunEvent),

    HarnessLoaded { id: String, source: String },
    HarnessLoadFailed { id: String, error: String },

    McpServerStarted { server: String, pool: String },
    McpServerExited { server: String, code: Option<i32> },
    McpServerUnhealthy { server: String, error: String },

    WorktreeCreated { worktree: WorktreeId, path: String, branch: Option<String> },
    WorktreeRemoved { worktree: WorktreeId, path: String },
    WorktreeStatusChanged { worktree: WorktreeId, dirty: bool, ahead: u32, behind: u32 },
    /// Two independent readers of git state disagreed, so no destructive action
    /// will be taken. See the worktree removal rules in `docs/spec/13-worktrees.md`.
    WorktreeStatusConflict { worktree: WorktreeId, detail: String },

    CacheScanFinished { workspace: WorkspaceId, roots: u32, disk_bytes: u64 },
    /// GC is *proposed*, never performed automatically unless explicitly enabled.
    CacheGcProposed { reclaimable_bytes: u64, items: u32 },
    CacheGcRemoved { path: String, bytes: u64, trash_id: String },

    Notify { urgency: Urgency, title: String, body: String },

    /// This subscriber fell behind and events were discarded. Sent instead of
    /// silently diverging, so a client always knows to resync.
    SubscriberLagged { dropped: u64, resume_seq: u64 },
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
            Self::HarnessLoaded { .. } | Self::HarnessLoadFailed { .. } => TopicSet::HARNESS,
            Self::McpServerStarted { .. }
            | Self::McpServerExited { .. }
            | Self::McpServerUnhealthy { .. } => TopicSet::MCP,
            Self::WorktreeCreated { .. }
            | Self::WorktreeRemoved { .. }
            | Self::WorktreeStatusChanged { .. }
            | Self::WorktreeStatusConflict { .. } => TopicSet::WORKTREE,
            Self::CacheScanFinished { .. }
            | Self::CacheGcProposed { .. }
            | Self::CacheGcRemoved { .. } => TopicSet::CACHE,
            Self::Notify { .. } | Self::SubscriberLagged { .. } => TopicSet::NOTIFY,
        }
    }

    /// True for events that may be discarded to protect the daemon.
    #[must_use]
    pub const fn is_droppable(&self) -> bool {
        match self {
            Self::Run(r) => r.is_droppable(),
            Self::WorktreeStatusChanged { .. } | Self::CacheScanFinished { .. } => true,
            _ => false,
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
            if let Some(s) = session {
                if !self.sessions.contains(&s) {
                    return false;
                }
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
            reason: Reason::Rule { name: "approval".into(), priority: 200, matched: "y/n".into() },
            duration_in_prev_ms: 1000,
            urgency: Urgency::High,
        });
        assert!(!p.is_droppable(), "losing a state change would hide a blocked agent");
        assert_eq!(p.topic(), TopicSet::RUN);
    }

    #[test]
    fn every_payload_maps_to_exactly_one_topic() {
        let samples = [
            Payload::DaemonStopping,
            Payload::SessionClosed { session: SessionId::from_parts(1, 1) },
            Payload::PaneBell { pane: PaneId::from_parts(1, 1) },
            Payload::Run(RunEvent::Orphaned { run: run_id(2) }),
            Payload::HarnessLoaded { id: "c".into(), source: "s".into() },
            Payload::McpServerExited { server: "fs".into(), code: Some(1) },
            Payload::WorktreeRemoved { worktree: WorktreeId::from_parts(1, 1), path: "/p".into() },
            Payload::CacheGcProposed { reclaimable_bytes: 1, items: 1 },
            Payload::Notify { urgency: Urgency::Low, title: "t".into(), body: "b".into() },
        ];
        for s in samples {
            let t = s.topic();
            assert_eq!(t.iter().count(), 1, "{s:?} should map to one topic, got {t:?}");
        }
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
        assert!(f.matches(&ev(Payload::CacheGcProposed { reclaimable_bytes: 0, items: 0 })));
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
            RunEvent::StateFlapping { run: r, transitions: 7, rules: vec![] }.run(),
            r
        );
    }

    #[test]
    fn default_subscription_is_a_coalesced_monitoring_feed() {
        let s = Subscription::default();
        assert_eq!(s.topics, TopicSet::monitoring());
        assert_eq!(s.coalesce_ms, 100);
        assert!(s.since_seq.is_none());
    }
}
