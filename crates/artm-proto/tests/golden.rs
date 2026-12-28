//! Wire-format stability.
//!
//! These tests exist because postcard is not self-describing. Reordering a struct
//! field or inserting an enum variant changes the bytes while the code still
//! compiles and every unit test still passes — and an older peer would then
//! silently mis-decode rather than fail. Pinning the exact bytes makes that a CI
//! failure instead of a field report.
//!
//! When one of these fails, the question is never "update the hex?" but "is this
//! change additive?". If it is not, bump `PROTO_MAJOR`. If it is, gate the new
//! message behind a `Features` bit and add a case here rather than editing one.
//!
//! The root `SPEC.md` promises that at 1.0 four things become permanent: every
//! enum variant tag, every feature bit value, the frame header layout, and the
//! socket path shape. This file is what makes that promise keepable, so it
//! covers all four **exhaustively** rather than by sampling. Every list of
//! variants below is followed by a wildcard-free `match`, so adding a variant is
//! a compile error here before it can be a silent wire change anywhere.

use std::path::Path;

use artm_core::{
    Confidence, Dir, Key, OutcomeClass, PaneId, Rect, Region, RunId, SessionId, Size, TaskState,
    Urgency, WindowId, WorkspaceId, WorktreeId,
};
use artm_grid::{Grid, Limits};
use artm_proto::event::{Event, EventFilter, Payload, Reason, RunEvent, Subscription, TopicSet};
use artm_proto::frame::{CHANNEL_CONTROL, FrameFlags, FrameHeader, HEADER_LEN, MAX_PAYLOAD};
use artm_proto::handshake::{Negotiated, socket_path};
use artm_proto::msg::{MAGIC, PROTO_MAJOR, PROTO_MINOR, TURN_PROTOCOL_RESERVED};
use artm_proto::{
    ClientCaps, ClientMsg, Codec, DaemonMsg, ErrorCode, Features, HelloError, LayoutOp,
    MessageCodec, PaneSummary, PostcardCodec, RunAction, ScrollTarget, SessionPath,
    SessionSnapshot, SessionSummary,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode<T: serde::Serialize>(v: &T) -> Vec<u8> {
    let mut out = Vec::new();
    PostcardCodec.encode(v, &mut out).expect("encode");
    out
}

/// The variant tag, which for postcard is the leading varint of the encoding.
///
/// Every enum in this protocol has fewer than 128 variants, so the tag is one
/// byte and a tag that needed two would itself be a wire change worth noticing.
fn tag<T: serde::Serialize>(v: &T) -> u8 {
    let bytes = encode(v);
    assert!(!bytes.is_empty(), "an enum must encode to at least its tag");
    assert!(bytes[0] < 0x80, "a multi-byte variant tag is itself a wire change");
    bytes[0]
}

/// Assert the exact bytes, and that they decode back to the same value.
fn pin<T>(value: &T, expected: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = encode(value);
    assert_eq!(
        hex(&bytes),
        expected,
        "\nwire format changed for {value:?}\n\
         If this change is additive, gate it behind a Features bit and add a new \
         case instead of editing this one. If it is not additive, bump PROTO_MAJOR."
    );
    let back: T = PostcardCodec.decode(&bytes).expect("decode");
    assert_eq!(&back, value, "value did not survive a roundtrip");
}

/// Assert that a list of variants occupies tags `0..n`, in order.
///
/// Positional by construction, which is the point: the list's *order* is the
/// wire contract, and a reordering is as breaking as an insertion.
fn pin_tags<T: serde::Serialize + std::fmt::Debug>(what: &str, variants: &[T]) {
    for (i, v) in variants.iter().enumerate() {
        let expected = u8::try_from(i).expect("fewer than 256 variants");
        assert_eq!(
            tag(v),
            expected,
            "{what} tag {expected} is no longer {v:?}. A variant was inserted, \
             removed or reordered in the middle of the enum, which renumbers \
             every variant after it; an old peer decodes the wrong one without \
             erroring. Append instead, and gate the new message on a Features bit."
        );
    }
}

// ---------------------------------------------------------------------------
// One sample per variant, for every enum that crosses the wire.
//
// Each list is followed by an exhaustive match. That match is the load-bearing
// part: it is what turns "somebody added a variant" into a compile error in this
// file, instead of a test that keeps passing while covering less than it claims.
// ---------------------------------------------------------------------------

fn pane() -> PaneId {
    PaneId::from_parts(3, 1)
}

fn run() -> RunId {
    RunId::from_parts(4, 1)
}

fn session() -> SessionId {
    SessionId::from_parts(1, 1)
}

fn window() -> WindowId {
    WindowId::from_parts(2, 1)
}

fn workspace() -> WorkspaceId {
    WorkspaceId::from_parts(5, 1)
}

fn worktree() -> WorktreeId {
    WorktreeId::from_parts(6, 1)
}

fn caps() -> ClientCaps {
    ClientCaps {
        size: Size::new(80, 24),
        truecolor: true,
        sync_output: true,
        kitty_kbd: false,
        mouse: true,
    }
}

fn summary() -> SessionSummary {
    SessionSummary {
        id: session(),
        name: "s".to_owned(),
        workspace: workspace(),
        worktree: None,
        panes: 1,
        windows: 1,
        attached: 1,
        run_states: vec![(TaskState::Working, 1)],
        created_ms: 1,
        last_activity_ms: 2,
        memory_bytes: 3,
    }
}

fn snapshot() -> SessionSnapshot {
    SessionSnapshot {
        summary: summary(),
        panes: vec![PaneSummary {
            id: pane(),
            window: window(),
            title: "t".to_owned(),
            size: Size::new(80, 24),
            rect: Rect::new(0, 0, 80, 24),
            run: Some(run()),
            state: Some(TaskState::Working),
            exited: None,
        }],
        focus: pane(),
        active_window: window(),
    }
}

fn grid_snapshot() -> artm_grid::Snapshot {
    let size = Size::new(4, 2);
    let mut g = Grid::new(size, Limits::default());
    g.feed(b"hi");
    g.snapshot(Region::viewport(size))
}

fn every_client_msg() -> Vec<ClientMsg> {
    let all = vec![
        ClientMsg::Hello {
            magic: MAGIC,
            proto_major: PROTO_MAJOR,
            proto_minor: PROTO_MINOR,
            codec: Codec::Postcard,
            client_version: "0.0.1".to_owned(),
            features: Features::TRUECOLOR,
        },
        ClientMsg::Ping { token: 7 },
        ClientMsg::ListSessions,
        ClientMsg::CreateSession {
            name: None,
            cwd: None,
            size: Size::new(80, 24),
            branch: None,
            from_ref: None,
        },
        ClientMsg::Attach { session: None, caps: caps(), passthrough: false },
        ClientMsg::Detach,
        ClientMsg::KillSession { session: session() },
        ClientMsg::KillServer,
        ClientMsg::Input { pane: pane(), bytes: b"hi".to_vec() },
        ClientMsg::Resize { size: Size::new(80, 24) },
        ClientMsg::SetLayout { window: window(), op: LayoutOp::Equalize },
        ClientMsg::Scroll { pane: pane(), to: ScrollTarget::Bottom },
        ClientMsg::RequestSnapshot { pane: pane(), region: Region::viewport(Size::new(80, 24)) },
        ClientMsg::Subscribe(Subscription::default()),
        ClientMsg::Unsubscribe,
        ClientMsg::SpawnRun {
            session: session(),
            pane: None,
            prompt: "fix the build".to_owned(),
            label: None,
        },
        ClientMsg::RunControl { run: run(), action: RunAction::Interrupt },
        ClientMsg::CheckProvider { probe: false },
        ClientMsg::Wait { run: Some(run()), label: None, state: None, timeout_ms: None },
        ClientMsg::ListSessionPaths,
        ClientMsg::ReportAgentState { token: "1.1".to_owned(), report: agent_report() },
        ClientMsg::ListAgents,
        ClientMsg::SpawnHarness {
            session: session(),
            harness: "claude".to_owned(),
            label: None,
            branch: None,
        },
        ClientMsg::ListWorktrees,
        ClientMsg::RemoveWorktree { worktree: worktree(), include_adopted: false },
        ClientMsg::ListWorktreeChanges,
        ClientMsg::CheckedAgentReport {
            token: "1.1".to_owned(),
            source: "shim".to_owned(),
            seq: 7,
            identity: artm_proto::ClaimedIdentity::default(),
            says: artm_proto::AgentClaim::State(agent_report()),
        },
        ClientMsg::ListAgentNotes,
        ClientMsg::ReportAgentTokens { token: "1.1".to_owned(), tokens: token_count() },
        ClientMsg::ListAgentTokens,
        ClientMsg::SpawnHarnessTask {
            session: session(),
            harness: "claude".to_owned(),
            label: None,
            branch: None,
            task: "fix the build".to_owned(),
        },
        ClientMsg::SpawnWith {
            session: session(),
            harness: "claude".to_owned(),
            label: None,
            branch: None,
            task: Some("fix the build".to_owned()),
            options: vec![("model".to_owned(), "opus".to_owned())],
        },
    ];
    for m in &all {
        match m {
            ClientMsg::Hello { .. }
            | ClientMsg::Ping { .. }
            | ClientMsg::ListSessions
            | ClientMsg::CreateSession { .. }
            | ClientMsg::Attach { .. }
            | ClientMsg::Detach
            | ClientMsg::KillSession { .. }
            | ClientMsg::KillServer
            | ClientMsg::Input { .. }
            | ClientMsg::Resize { .. }
            | ClientMsg::SetLayout { .. }
            | ClientMsg::Scroll { .. }
            | ClientMsg::RequestSnapshot { .. }
            | ClientMsg::Subscribe(_)
            | ClientMsg::Unsubscribe
            | ClientMsg::SpawnRun { .. }
            | ClientMsg::RunControl { .. }
            | ClientMsg::CheckProvider { .. }
            | ClientMsg::Wait { .. }
            | ClientMsg::ListSessionPaths
            | ClientMsg::ReportAgentState { .. }
            | ClientMsg::ListAgents
            | ClientMsg::SpawnHarness { .. }
            | ClientMsg::ListWorktrees
            | ClientMsg::RemoveWorktree { .. }
            | ClientMsg::ListWorktreeChanges
            | ClientMsg::CheckedAgentReport { .. }
            | ClientMsg::ListAgentNotes
            | ClientMsg::ReportAgentTokens { .. }
            | ClientMsg::ListAgentTokens
            | ClientMsg::SpawnHarnessTask { .. }
            | ClientMsg::SpawnWith { .. } => {}
        }
    }
    all
}

fn every_daemon_msg() -> Vec<DaemonMsg> {
    let all = vec![
        DaemonMsg::HelloOk {
            proto_major: PROTO_MAJOR,
            proto_minor: PROTO_MINOR,
            features: Features::TRUECOLOR,
            daemon_version: "0.0.1".to_owned(),
            client_id: artm_core::ClientId::from_parts(0, 1),
        },
        DaemonMsg::HelloErr { reason: HelloError::BadMagic },
        DaemonMsg::Pong { token: 7 },
        DaemonMsg::SessionList(vec![summary()]),
        DaemonMsg::Attached { session: Box::new(snapshot()), epoch: 1 },
        DaemonMsg::Detached,
        DaemonMsg::FrameDelta { epoch: 1, panes: vec![], focus: pane() },
        DaemonMsg::Snapshot { pane: pane(), grid: Box::new(grid_snapshot()) },
        DaemonMsg::Passthrough { pane: pane(), bytes: b"hi".to_vec() },
        DaemonMsg::PaneTitle { pane: pane(), title: "t".to_owned() },
        DaemonMsg::PaneBell { pane: pane() },
        DaemonMsg::PaneExit { pane: pane(), code: Some(3), signal: None },
        DaemonMsg::Events(vec![Event { seq: 1, ts_ms: 2, payload: Payload::DaemonStopping }]),
        DaemonMsg::WaitResult {
            run: run(),
            state: TaskState::Finished,
            code: Some(0),
            timed_out: false,
        },
        DaemonMsg::ProviderStatus(Box::new(provider_status())),
        DaemonMsg::Error { code: ErrorCode::NotFound, text: "nope".to_owned() },
        DaemonMsg::SessionPaths(vec![SessionPath {
            session: session(),
            cwd: "/home/fey/Programming/artm".to_owned(),
        }]),
        DaemonMsg::AgentList(vec![agent_summary()]),
        DaemonMsg::WorktreeList {
            worktrees: vec![worktree_summary()],
            removal: Some(artm_proto::RemovalResult {
                worktree: worktree(),
                refusals: vec!["the worktree has uncommitted changes".to_owned()],
            }),
        },
        DaemonMsg::WorktreeChanges(vec![worktree_changed()]),
        DaemonMsg::DetachedBecause {
            reason: artm_proto::DetachReason::LastPaneExited {
                pane: pane(),
                code: Some(0),
                signal: None,
            },
        },
        DaemonMsg::AgentNotes(vec![agent_note()]),
        DaemonMsg::AgentTokens(vec![artm_proto::RunTokens {
            run: artm_core::RunId::from_parts(0, 1),
            tokens: token_count(),
        }]),
    ];
    for m in &all {
        match m {
            DaemonMsg::HelloOk { .. }
            | DaemonMsg::HelloErr { .. }
            | DaemonMsg::Pong { .. }
            | DaemonMsg::SessionList(_)
            | DaemonMsg::Attached { .. }
            | DaemonMsg::Detached
            | DaemonMsg::FrameDelta { .. }
            | DaemonMsg::Snapshot { .. }
            | DaemonMsg::Passthrough { .. }
            | DaemonMsg::PaneTitle { .. }
            | DaemonMsg::PaneBell { .. }
            | DaemonMsg::PaneExit { .. }
            | DaemonMsg::Events(_)
            | DaemonMsg::WaitResult { .. }
            | DaemonMsg::ProviderStatus(_)
            | DaemonMsg::Error { .. }
            | DaemonMsg::SessionPaths(_)
            | DaemonMsg::AgentList(_)
            | DaemonMsg::WorktreeList { .. }
            | DaemonMsg::WorktreeChanges(_)
            | DaemonMsg::DetachedBecause { .. }
            | DaemonMsg::AgentNotes(_)
            | DaemonMsg::AgentTokens(_) => {}
        }
    }
    all
}

fn agent_report() -> artm_proto::AgentReport {
    artm_proto::AgentReport {
        state: TaskState::AwaitingInput,
        confidence: Confidence::Certain,
        note: Some("may I apply the patch?".to_owned()),
        label: None,
    }
}

fn worktree_summary() -> artm_proto::WorktreeSummary {
    artm_proto::WorktreeSummary {
        id: worktree(),
        path: "/home/fey/.local/share/artm/wt/artm/fix-1".to_owned(),
        repo: "/home/fey/Programming/artm".to_owned(),
        branch: Some("artm/fix-1".to_owned()),
        created_by_artm: true,
        in_use_by: 1,
    }
}

fn agent_note() -> artm_proto::AgentNote {
    artm_proto::AgentNote {
        run: artm_core::RunId::from_parts(0, 1),
        state_since_ms: 1,
        note: Some("y?".to_owned()),
    }
}

fn token_count() -> artm_proto::TokenCount {
    artm_proto::TokenCount { input: 1, cached: 2, output: 3 }
}

fn worktree_changed() -> artm_proto::WorktreeChanged {
    artm_proto::WorktreeChanged { worktree: worktree(), uncommitted: 3, commits: 2 }
}

fn agent_summary() -> artm_proto::AgentSummary {
    artm_proto::AgentSummary {
        session: session(),
        pane: pane(),
        run: run(),
        label: Some("review".to_owned()),
        harness: Some("claude".to_owned()),
        state: TaskState::Working,
        confidence: Confidence::Certain,
        exit_code: None,
        worktree: None,
    }
}

fn provider_status() -> artm_proto::ProviderStatus {
    artm_proto::ProviderStatus {
        kind: "anthropic".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        effort: "high".to_owned(),
        endpoint: "https://api.anthropic.com".to_owned(),
        credential_source: "environment variable $ANTHROPIC_API_KEY".to_owned(),
        credential: None,
        credential_error: Some("unset".to_owned()),
        provider_reachable: true,
        probe: None,
    }
}

fn every_detach_reason() -> Vec<artm_proto::DetachReason> {
    let all = vec![
        artm_proto::DetachReason::LastPaneExited { pane: pane(), code: Some(0), signal: None },
        artm_proto::DetachReason::SessionKilled,
    ];
    for r in &all {
        match r {
            artm_proto::DetachReason::LastPaneExited { .. }
            | artm_proto::DetachReason::SessionKilled => {}
        }
    }
    all
}

fn every_probe_verdict() -> Vec<artm_proto::ProbeVerdict> {
    use artm_proto::ProbeVerdict as V;
    let all =
        vec![V::Accepted, V::NotImplemented, V::Unauthorized, V::ModelRejected, V::Unreachable];
    for v in &all {
        match v {
            V::Accepted
            | V::NotImplemented
            | V::Unauthorized
            | V::ModelRejected
            | V::Unreachable => {}
        }
    }
    all
}

fn every_run_action() -> Vec<RunAction> {
    let all = vec![
        RunAction::Interrupt,
        RunAction::Kill,
        RunAction::SetLabel { label: "l".to_owned() },
        RunAction::Restart,
    ];
    for a in &all {
        match a {
            RunAction::Interrupt
            | RunAction::Kill
            | RunAction::SetLabel { .. }
            | RunAction::Restart => {}
        }
    }
    all
}

fn every_layout_op() -> Vec<LayoutOp> {
    let all = vec![
        LayoutOp::Split { pane: pane(), dir: Dir::Left },
        LayoutOp::Close { pane: pane() },
        LayoutOp::Focus { pane: pane() },
        LayoutOp::FocusDir { dir: Dir::Left },
        LayoutOp::Resize { pane: pane(), dir: Dir::Left, delta: 1 },
        LayoutOp::Swap { a: pane(), b: pane() },
        LayoutOp::Zoom { pane: pane(), on: true },
        LayoutOp::Equalize,
        LayoutOp::NewWindow,
        LayoutOp::SelectWindow,
        LayoutOp::CycleWindow { delta: 1 },
        LayoutOp::CloseWindow,
    ];
    for o in &all {
        match o {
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
    }
    all
}

fn every_scroll_target() -> Vec<ScrollTarget> {
    let all = vec![
        ScrollTarget::Lines(-1),
        ScrollTarget::Pages(1),
        ScrollTarget::Bottom,
        ScrollTarget::Top,
        ScrollTarget::Row(-5),
    ];
    for t in &all {
        match t {
            ScrollTarget::Lines(_)
            | ScrollTarget::Pages(_)
            | ScrollTarget::Bottom
            | ScrollTarget::Top
            | ScrollTarget::Row(_) => {}
        }
    }
    all
}

fn every_hello_error() -> Vec<HelloError> {
    let all = vec![
        HelloError::BadMagic,
        HelloError::MajorMismatch { daemon: 1, client: 0 },
        HelloError::UnsupportedCodec { codec: Codec::Json },
        HelloError::Unauthorized,
        HelloError::ServerShuttingDown,
    ];
    for e in &all {
        match e {
            HelloError::BadMagic
            | HelloError::MajorMismatch { .. }
            | HelloError::UnsupportedCodec { .. }
            | HelloError::Unauthorized
            | HelloError::ServerShuttingDown => {}
        }
    }
    all
}

fn every_error_code() -> Vec<ErrorCode> {
    let all = vec![
        ErrorCode::NotFound,
        ErrorCode::AlreadyExists,
        ErrorCode::InvalidRequest,
        ErrorCode::FeatureNotNegotiated,
        ErrorCode::Refused,
        ErrorCode::Internal,
        ErrorCode::Busy,
    ];
    for c in &all {
        match c {
            ErrorCode::NotFound
            | ErrorCode::AlreadyExists
            | ErrorCode::InvalidRequest
            | ErrorCode::FeatureNotNegotiated
            | ErrorCode::Refused
            | ErrorCode::Internal
            | ErrorCode::Busy => {}
        }
    }
    all
}

fn every_codec() -> Vec<Codec> {
    let all = vec![Codec::Postcard, Codec::Json];
    for c in &all {
        match c {
            Codec::Postcard | Codec::Json => {}
        }
    }
    all
}

fn every_reason() -> Vec<Reason> {
    let all = vec![
        Reason::Quiescence { idle_ms: 10_000 },
        Reason::Exited { code: Some(0), signal: None },
        Reason::Starting,
        Reason::FramingLost { detail: "no end record".to_owned() },
        Reason::ModelAsked,
        Reason::HarnessReported { detail: Some("waiting on a review".to_owned()) },
    ];
    for r in &all {
        match r {
            Reason::Quiescence { .. }
            | Reason::Exited { .. }
            | Reason::Starting
            | Reason::FramingLost { .. }
            | Reason::ModelAsked
            | Reason::HarnessReported { .. } => {}
        }
    }
    all
}

fn every_run_event() -> Vec<RunEvent> {
    let all = vec![
        RunEvent::Started { run: run(), pane: pane(), label: None, worktree: Some(worktree()) },
        RunEvent::StateChanged {
            run: run(),
            from: TaskState::Working,
            to: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            reason: Reason::Quiescence { idle_ms: 10_000 },
            duration_in_prev_ms: 1,
            urgency: Urgency::High,
        },
        RunEvent::Metrics {
            run: run(),
            cpu_pct: 0.0,
            cpu_ewma: 0.0,
            rss_bytes: 1,
            children: 0,
            out_bytes: 2,
            idle_ms: 3,
        },
        RunEvent::Finished {
            run: run(),
            code: Some(0),
            signal: None,
            outcome: OutcomeClass::Success,
            duration_ms: 1,
            worktree_dirty: false,
        },
        RunEvent::Orphaned { run: run() },
    ];
    for e in &all {
        match e {
            RunEvent::Started { .. }
            | RunEvent::StateChanged { .. }
            | RunEvent::Metrics { .. }
            | RunEvent::Finished { .. }
            | RunEvent::Orphaned { .. } => {}
        }
    }
    all
}

fn every_payload() -> Vec<Payload> {
    let all = vec![
        Payload::DaemonStarted { version: "0.0.1".to_owned() },
        Payload::DaemonStopping,
        Payload::ConfigReloaded { ok: true, errors: vec![] },
        Payload::SessionCreated {
            session: session(),
            name: "s".to_owned(),
            workspace: workspace(),
        },
        Payload::SessionClosed { session: session() },
        Payload::SessionAttached { session: session(), clients: 1 },
        Payload::SessionDetached { session: session(), clients: 0 },
        Payload::PaneCreated { pane: pane(), session: session() },
        Payload::PaneClosed { pane: pane() },
        Payload::PaneTitleChanged { pane: pane(), title: "t".to_owned() },
        Payload::PaneExited { pane: pane(), code: Some(0), signal: None },
        Payload::PaneBell { pane: pane() },
        Payload::Run(RunEvent::Orphaned { run: run() }),
        Payload::WorktreeCreated { worktree: worktree(), path: "/p".to_owned(), branch: None },
        Payload::WorktreeRemoved { worktree: worktree(), path: "/p".to_owned() },
        Payload::WorktreeStatusChanged { worktree: worktree(), dirty: true, ahead: 1, behind: 0 },
        Payload::WorktreeStatusConflict { worktree: worktree(), detail: "d".to_owned() },
        Payload::Notify { urgency: Urgency::Low, title: "t".to_owned(), body: "b".to_owned() },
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

// `artm-core` owns these four, and `artm-proto` is what puts them on a socket,
// so their tags are this crate's wire contract to defend even though the
// definitions live next door. `artm-tests`' `vocabulary.rs` proves they are
// core's types and not copies; this proves their numbering.

fn every_task_state() -> Vec<TaskState> {
    let all = vec![
        TaskState::Starting,
        TaskState::Working,
        TaskState::Idle,
        TaskState::AwaitingInput,
        TaskState::Stalled,
        TaskState::Finished,
        TaskState::Failed,
        TaskState::Killed,
        TaskState::Unknown,
    ];
    for s in &all {
        match s {
            TaskState::Starting
            | TaskState::Working
            | TaskState::Idle
            | TaskState::AwaitingInput
            | TaskState::Stalled
            | TaskState::Finished
            | TaskState::Failed
            | TaskState::Killed
            | TaskState::Unknown => {}
        }
    }
    all
}

fn every_confidence() -> Vec<Confidence> {
    let all = vec![Confidence::Low, Confidence::Medium, Confidence::Certain];
    for c in &all {
        match c {
            Confidence::Low | Confidence::Medium | Confidence::Certain => {}
        }
    }
    all
}

fn every_outcome_class() -> Vec<OutcomeClass> {
    let all = vec![
        OutcomeClass::Success,
        OutcomeClass::Failure,
        OutcomeClass::UserAbort,
        OutcomeClass::Timeout,
        OutcomeClass::Crash,
    ];
    for o in &all {
        match o {
            OutcomeClass::Success
            | OutcomeClass::Failure
            | OutcomeClass::UserAbort
            | OutcomeClass::Timeout
            | OutcomeClass::Crash => {}
        }
    }
    all
}

fn every_urgency() -> Vec<Urgency> {
    let all = vec![Urgency::Low, Urgency::Normal, Urgency::High];
    for u in &all {
        match u {
            Urgency::Low | Urgency::Normal | Urgency::High => {}
        }
    }
    all
}

// ---------------------------------------------------------------------------
// Pinned encodings. These are whole messages rather than bare tags, so they
// catch a reordered or retyped *field* as well as a renumbered variant.
// ---------------------------------------------------------------------------

#[test]
fn hello_is_pinned() {
    pin(
        &ClientMsg::Hello {
            magic: MAGIC,
            proto_major: PROTO_MAJOR,
            // A literal, not `PROTO_MINOR`. What this test pins is the *layout*
            // — which fields, in which order, encoded how — and the minor
            // version is a value carried in one of those fields. Interpolating
            // the constant made every additive change fail here with a message
            // telling the reader to make the change additive, which it already
            // was.
            proto_minor: 1,
            codec: Codec::Postcard,
            client_version: "0.0.1".to_owned(),
            features: Features::TRUECOLOR,
        },
        "004152544d00010005302e302e3101",
    );
}

/// The minor version is a value and must stay encodable as one byte at that
/// position, which is what keeps [`hello_is_pinned`]'s literal honest.
#[test]
fn the_minor_version_still_fits_where_hello_pins_it() {
    const { assert!(PROTO_MINOR < 0x80, "a multi-byte minor version moves every field after it") }
}

#[test]
fn list_sessions_is_a_single_tag_byte() {
    // A bare variant must stay one byte: this is the cheapest possible message and
    // the clearest signal that variant ordering has shifted.
    pin(&ClientMsg::ListSessions, "02");
}

#[test]
fn input_is_pinned() {
    pin(
        &ClientMsg::Input { pane: PaneId::from_parts(3, 1), bytes: b"hi".to_vec() },
        "088480808010026869",
    );
}

#[test]
fn attach_is_pinned() {
    pin(
        &ClientMsg::Attach { session: None, caps: caps(), passthrough: false },
        "040050180101000100",
    );
}

/// The post-pivot shape of a run request: no harness to name, no argv to
/// forward, and a prompt that is no longer optional.
#[test]
fn spawn_run_is_pinned() {
    pin(
        &ClientMsg::SpawnRun {
            session: SessionId::from_parts(1, 1),
            pane: None,
            prompt: "fix the build".to_owned(),
            label: None,
        },
        "0f8280808010000d66697820746865206275696c6400",
    );
}

#[test]
fn pong_is_pinned() {
    pin(&DaemonMsg::Pong { token: 7 }, "0207");
}

/// The last pane's exit ends the session, and this is the message that says so.
///
/// Pinned whole because it is the *appended* variant: tag 20 is the contract
/// that an older peer never sees this at all, and the body repeats the pane and
/// code of the `PaneExit` below it.
#[test]
fn a_detach_with_a_reason_is_pinned() {
    pin(
        &DaemonMsg::DetachedBecause {
            reason: artm_proto::DetachReason::LastPaneExited {
                pane: PaneId::from_parts(0, 1),
                code: Some(3),
                signal: None,
            },
        },
        "14008180808010010600",
    );
}

/// What each agent last said. Pinned whole because it is appended: tag 21 is
/// the contract that an older peer never sees it, and the body is the run, the
/// time and the note, in that order.
#[test]
fn agent_notes_are_pinned() {
    pin(&DaemonMsg::AgentNotes(vec![agent_note()]), "15018180808010010102793f");
}

/// What each agent has spent. Pinned whole for the same reason: tag 22 on
/// the daemon's side, and the body is the run and the input, cached and
/// output counts, in that order. The report that carries one the other way
/// is tag 28, the token and then the same three counts.
#[test]
fn agent_tokens_are_pinned() {
    pin(
        &DaemonMsg::AgentTokens(vec![artm_proto::RunTokens {
            run: artm_core::RunId::from_parts(0, 1),
            tokens: token_count(),
        }]),
        "16018180808010010203",
    );
    pin(
        &ClientMsg::ReportAgentTokens { token: "1.1".to_owned(), tokens: token_count() },
        "1c03312e31010203",
    );
}

/// A spawn with a task. Pinned whole because it is appended: tag 30 is the
/// contract that a daemon from before minor 15 is never sent it, and the body
/// is `SpawnHarness`'s four fields with the task after them.
#[test]
fn a_spawn_with_a_task_is_pinned() {
    pin(
        &ClientMsg::SpawnHarnessTask {
            session: SessionId::from_parts(1, 1),
            harness: "codex".to_owned(),
            label: None,
            branch: None,
            task: "fix it".to_owned(),
        },
        "1e828080801005636f646578000006666978206974",
    );
}

/// A spawn with option values. Pinned whole because it is appended: tag 31
/// is the contract that a daemon from before minor 16 is never sent it, and
/// the body is `SpawnHarnessTask`'s fields with the task made optional and the
/// options after it as (name, value) pairs.
#[test]
fn a_spawn_with_options_is_pinned() {
    pin(
        &ClientMsg::SpawnWith {
            session: SessionId::from_parts(1, 1),
            harness: "codex".to_owned(),
            label: None,
            branch: None,
            task: Some("fix it".to_owned()),
            options: vec![("model".to_owned(), "o3".to_owned())],
        },
        "1f828080801005636f6465780000010666697820697401056d6f64656c026f33",
    );
}

/// The reasons a daemon ends an attachment, in their wire order.
#[test]
fn every_detach_reason_keeps_its_tag() {
    pin_tags("DetachReason", &every_detach_reason());
    assert_eq!(every_detach_reason().len(), 2);
}

#[test]
fn pane_exit_is_pinned() {
    pin(
        &DaemonMsg::PaneExit { pane: PaneId::from_parts(0, 1), code: Some(3), signal: None },
        "0b8180808010010600",
    );
}

/// A state change is the event the whole product exists to deliver, so its
/// encoding is pinned whole: the `TaskState` pair, the `Confidence`, the
/// `Reason` and the `Urgency` are all `artm-core`'s or this crate's, and all
/// four are numbered.
#[test]
fn a_state_change_event_is_pinned() {
    pin(
        &RunEvent::StateChanged {
            run: RunId::from_parts(4, 1),
            from: TaskState::Working,
            to: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            reason: Reason::Quiescence { idle_ms: 10_000 },
            duration_in_prev_ms: 1,
            urgency: Urgency::High,
        },
        "01858080801001030200904e0102",
    );
}

// ---------------------------------------------------------------------------
// Every variant tag of every wire enum.
// ---------------------------------------------------------------------------

#[test]
fn every_client_msg_variant_keeps_its_tag() {
    pin_tags("ClientMsg", &every_client_msg());
    assert_eq!(every_client_msg().len(), 32, "ClientMsg's variant count is itself pinned");
}

#[test]
fn every_daemon_msg_variant_keeps_its_tag() {
    pin_tags("DaemonMsg", &every_daemon_msg());
    assert_eq!(every_daemon_msg().len(), 23, "DaemonMsg's variant count is itself pinned");
}

/// The probe's verdict is the one field of a `ProviderStatus` a script would
/// branch on, so its tags are pinned like any other wire enum.
#[test]
fn every_probe_verdict_keeps_its_tag() {
    pin_tags("ProbeVerdict", &every_probe_verdict());
    assert_eq!(every_probe_verdict().len(), 5);
    assert!(artm_proto::ProbeVerdict::Accepted.is_proven());
    for v in every_probe_verdict().into_iter().skip(1) {
        assert!(!v.is_proven(), "only Accepted proves anything: {v:?}");
    }
}

/// What a reporter says is an enum on the wire like any other, so a release
/// must keep its tag.
///
/// If this regresses, a `CheckedAgentReport` carrying a state decodes at the
/// daemon as a release — the run would be handed back to "whatever the daemon
/// knows" by the very message that was telling it something.
#[test]
fn a_release_keeps_its_tag_beside_a_state() {
    pin_tags(
        "AgentClaim",
        &[artm_proto::AgentClaim::State(agent_report()), artm_proto::AgentClaim::Release],
    );
    pin(&artm_proto::AgentClaim::Release, "01");
}

#[test]
fn every_run_action_variant_keeps_its_tag() {
    pin_tags("RunAction", &every_run_action());
    assert_eq!(every_run_action().len(), 4);
    // Tag 3 and nothing earlier: `Restart` was appended, which is the only way
    // a `RunAction` may grow, because the action is a *field* and an old peer
    // reads a renumbered field without erroring.
    pin(&RunAction::Restart, "03");
}

#[test]
fn every_layout_op_variant_keeps_its_tag() {
    pin_tags("LayoutOp", &every_layout_op());
    assert_eq!(every_layout_op().len(), 12);
    // The window half rides a field's value, so the gate is on the op and not
    // on the message that carries it: pinning the split here is what stops a
    // later edit from gating `Split` or ungating `CycleWindow`.
    for op in every_layout_op() {
        let expected = if op.is_window_op() { Some(Features::TABS) } else { None };
        assert_eq!(op.required_feature(), expected, "{op:?}");
        assert_eq!(
            ClientMsg::SetLayout { window: window(), op }.required_feature(),
            expected,
            "a layout message must require exactly what its op does: {op:?}"
        );
    }
}

#[test]
fn every_scroll_target_variant_keeps_its_tag() {
    pin_tags("ScrollTarget", &every_scroll_target());
    assert_eq!(every_scroll_target().len(), 5);
}

#[test]
fn every_hello_error_variant_keeps_its_tag() {
    pin_tags("HelloError", &every_hello_error());
    assert_eq!(every_hello_error().len(), 5);
}

/// A machine-readable code exists so scripts do not parse English. A renumbered
/// code would make every such script wrong without making any of them fail.
#[test]
fn every_error_code_variant_keeps_its_tag() {
    pin_tags("ErrorCode", &every_error_code());
    assert_eq!(every_error_code().len(), 7);
}

/// The codec id is also a byte in the frame header, so it is pinned twice: once
/// as a serde tag and once through `Codec::from_u8`.
#[test]
fn every_codec_variant_keeps_its_tag() {
    pin_tags("Codec", &every_codec());
    assert_eq!(Codec::from_u8(0), Some(Codec::Postcard));
    assert_eq!(Codec::from_u8(1), Some(Codec::Json));
    assert_eq!(Codec::from_u8(2), None, "an unknown codec must be refused, not guessed");
}

#[test]
fn every_reason_variant_keeps_its_tag() {
    pin_tags("Reason", &every_reason());
    assert_eq!(every_reason().len(), 6);
}

#[test]
fn every_run_event_variant_keeps_its_tag() {
    pin_tags("RunEvent", &every_run_event());
    assert_eq!(every_run_event().len(), 5);
}

#[test]
fn every_payload_variant_keeps_its_tag() {
    pin_tags("Payload", &every_payload());
    assert_eq!(every_payload().len(), 19, "Payload's variant count is itself pinned");
}

#[test]
fn every_task_state_variant_keeps_its_tag() {
    pin_tags("TaskState", &every_task_state());
    assert_eq!(every_task_state().len(), 9);
}

#[test]
fn every_confidence_variant_keeps_its_tag() {
    pin_tags("Confidence", &every_confidence());
}

#[test]
fn every_outcome_class_variant_keeps_its_tag() {
    pin_tags("OutcomeClass", &every_outcome_class());
}

#[test]
fn every_urgency_variant_keeps_its_tag() {
    pin_tags("Urgency", &every_urgency());
}

/// Documents the limitation the feature-gating rule exists to work around.
#[test]
fn an_unknown_variant_tag_is_an_error_rather_than_being_skipped() {
    // Tag 250 is not a ClientMsg variant.
    let result: Result<ClientMsg, _> = PostcardCodec.decode(&[250, 0, 0, 0]);
    assert!(
        result.is_err(),
        "postcard cannot skip unknown variants, which is exactly why every \
         additive message must be gated behind a negotiated Features bit"
    );
}

// ---------------------------------------------------------------------------
// Bit values. A bitflag set is exchanged as an integer, so a renumbered bit is
// read as a different capability rather than as an error.
// ---------------------------------------------------------------------------

#[test]
fn feature_bits_keep_their_values() {
    assert_eq!(Features::TRUECOLOR.bits(), 1 << 0);
    assert_eq!(Features::MOUSE_SGR.bits(), 1 << 1);
    assert_eq!(Features::KITTY_KBD.bits(), 1 << 2);
    assert_eq!(Features::SYNC_OUTPUT.bits(), 1 << 3);
    assert_eq!(Features::EVENTS.bits(), 1 << 4);
    assert_eq!(Features::PASSTHROUGH.bits(), 1 << 5);
    assert_eq!(Features::SCROLLBACK.bits(), 1 << 6);
    assert_eq!(Features::JSON_CODEC.bits(), 1 << 7);
    // Bit 16, not bit 8: 8..=15 are promised to the turn protocol, so the first
    // bit allocated after that promise was made is the first one above it.
    assert_eq!(Features::PROVIDER_CHECK.bits(), 1 << 16);
    // Bit 17: the next one up, taken by the same rule.
    assert_eq!(Features::SESSION_PATHS.bits(), 1 << 17);
    // 18 and 19: the agent vocabulary, split so that a daemon which observes
    // but does not start things can withhold the half that runs a command.
    assert_eq!(Features::AGENT_STATE.bits(), 1 << 18);
    assert_eq!(Features::HARNESS_SPAWN.bits(), 1 << 19);
    // Bit 20: listing and removing worktrees. Its own bit because removing
    // deletes a directory, and a deployment that hands out no removals
    // withholds exactly this.
    assert_eq!(Features::WORKTREE_ADMIN.bits(), 1 << 20);
    // Bit 21: the restart rung. A bit of its own and not `HARNESS_SPAWN`'s,
    // because what it gates is whether the peer can decode `RunAction`'s tag 3
    // at all — a daemon built before the tag existed advertises
    // `HARNESS_SPAWN` and would mis-decode a restart.
    assert_eq!(Features::RUN_RESTART.bits(), 1 << 21);
    // Bit 22: the window half of `LayoutOp`, which wanted 21 and could not have
    // it. Two features on one bit is a silent mis-negotiation — each peer reads
    // the other as offering the capability it has itself — and this assertion
    // is the only place that could have caught it.
    assert_eq!(Features::TABS.bits(), 1 << 22);
    // Bit 23: whether a worktree has changes in it. Its own bit because the
    // answer costs the daemon a `git status` on a timer, and a deployment that
    // would rather not pay for that withholds exactly this while the listing
    // keeps working.
    //
    // It wanted 21 too, and was renumbered to 23 while `TABS` was in flight
    // for 22 — so 23 was allocated before 22 was taken, and the two landed in
    // the opposite order. Nothing in the finished file shows that, which is the
    // point: **a bit is assigned centrally and never derived from what looks
    // free in the tree you happen to have.** The union check below is what
    // turns a repeat of this into a build failure.
    assert_eq!(Features::WORKTREE_CHANGES.bits(), 1 << 23);
    // Bit 24: the three rules a state report must obey. The first bit in this
    // list that was *handed out* before its branch existed rather than read off
    // a base that was about to move, which is the procedure 21, 22 and 23
    // between them paid for.
    assert_eq!(Features::REPORT_RULES.bits(), 1 << 24);
    // Bit 25: a detach that says why it happened. Handed out centrally too,
    // and the second bit in this list that was never read off a moving base.
    assert_eq!(Features::DETACH_REASON.bits(), 1 << 25);
    // Bit 26: what each agent last said, for a client that attached after.
    // Taken as the next free bit on its branch; see `PROTO_MINOR`.
    assert_eq!(Features::AGENT_NOTES.bits(), 1 << 26);
    // Bit 27: what each agent has spent, in tokens. Taken the same way.
    assert_eq!(Features::AGENT_TOKENS.bits(), 1 << 27);
    // Bit 28: a harness started with a task. Handed out centrally.
    assert_eq!(Features::SPAWN_TASK.bits(), 1 << 28);
    // Bit 29: a harness started with option values. Handed out centrally.
    assert_eq!(Features::SPAWN_OPTIONS.bits(), 1 << 29);
    assert_eq!(
        Features::all().bits(),
        0x3fff_00ff,
        "twenty-two bits are allocated; a twenty-third means a bit was taken without \
         a golden, or taken out of the range reserved for the turn protocol"
    );
    // The set is exchanged as a transparent u32, so the width is wire too.
    pin(&Features::SCROLLBACK, "40");
    pin(&Features::all(), "ff81fcff03");
    // No bit is allocated twice. `bitflags` is happy to define two names for
    // one value, and every other assertion in this test passes when it does.
    let named = [
        Features::TRUECOLOR,
        Features::MOUSE_SGR,
        Features::KITTY_KBD,
        Features::SYNC_OUTPUT,
        Features::EVENTS,
        Features::PASSTHROUGH,
        Features::SCROLLBACK,
        Features::JSON_CODEC,
        Features::PROVIDER_CHECK,
        Features::SESSION_PATHS,
        Features::AGENT_STATE,
        Features::HARNESS_SPAWN,
        Features::WORKTREE_ADMIN,
        Features::RUN_RESTART,
        Features::TABS,
        Features::WORKTREE_CHANGES,
        Features::REPORT_RULES,
        Features::DETACH_REASON,
        Features::AGENT_NOTES,
        Features::AGENT_TOKENS,
        Features::SPAWN_TASK,
        Features::SPAWN_OPTIONS,
    ];
    let mut union = Features::empty();
    for f in named {
        assert!(!union.intersects(f), "{f:?} shares a bit with a feature before it");
        union |= f;
    }
    assert_eq!(union, Features::all(), "a named bit is missing from this list, or all() grew one");
}

#[test]
fn topic_bits_keep_their_values() {
    assert_eq!(TopicSet::FRAMES.bits(), 1 << 0);
    assert_eq!(TopicSet::DAEMON.bits(), 1 << 1);
    assert_eq!(TopicSet::SESSION.bits(), 1 << 2);
    assert_eq!(TopicSet::PANE.bits(), 1 << 3);
    assert_eq!(TopicSet::RUN.bits(), 1 << 4);
    assert_eq!(TopicSet::METRICS.bits(), 1 << 5);
    assert_eq!(TopicSet::WORKTREE.bits(), 1 << 6);
    assert_eq!(TopicSet::NOTIFY.bits(), 1 << 7);
    assert_eq!(TopicSet::all().bits(), 0xff, "eight topics are allocated");
    pin(&TopicSet::monitoring(), "d401");
}

/// `FrameFlags` never goes through serde — it is one byte of the frame header —
/// so its values are pinned through the header instead.
#[test]
fn frame_flag_bits_keep_their_values() {
    assert_eq!(FrameFlags::COMPRESSED.bits(), 1 << 0);
    assert_eq!(FrameFlags::MORE.bits(), 1 << 1);
    assert_eq!(FrameFlags::URGENT.bits(), 1 << 2);
    assert_eq!(FrameFlags::all().bits(), 0b111, "three flags are allocated");
}

/// The reservation in `TURN_PROTOCOL_RESERVED` is only a reservation if
/// something notices when it is spent.
#[test]
fn the_turn_protocols_reserved_bits_are_still_unallocated() {
    assert_eq!(
        Features::all().bits() & TURN_PROTOCOL_RESERVED,
        0,
        "a feature bit was taken from the range reserved for the turn protocol. \
         That is allowed — but read msg::TURN_PROTOCOL_RESERVED's five-step rule \
         first, add a golden for the new bit, and then update this test."
    );
    assert_eq!(
        TopicSet::all().bits() & TopicSet::TURN_PROTOCOL_RESERVED,
        0,
        "a topic bit was taken from the reserved range; see the same rule"
    );
    assert_eq!(TURN_PROTOCOL_RESERVED, 0xff00, "the reserved range is itself a promise");
}

// ---------------------------------------------------------------------------
// The frame header layout and the socket path shape: the other two things the
// root SPEC.md freezes at 1.0.
// ---------------------------------------------------------------------------

#[test]
fn the_frame_header_layout_is_pinned() {
    assert_eq!(HEADER_LEN, 8, "u32 len | u8 codec | u8 flags | u16 channel");
    assert_eq!(MAX_PAYLOAD, 16 * 1024 * 1024);
    assert_eq!(CHANNEL_CONTROL, 0);

    let h = FrameHeader {
        len: 0x0001_0203,
        codec: Codec::Json,
        flags: FrameFlags::URGENT | FrameFlags::MORE,
        channel: 0x1092,
    };
    assert_eq!(
        hex(&h.encode()),
        "03020100" // len, little-endian
            .to_owned()
            + "01" // codec: Json
            + "06" // flags: MORE | URGENT
            + "9210", // channel, little-endian
        "the header is read by a peer eight bytes at a time; every field's \
         offset, width and endianness is wire"
    );
    assert_eq!(FrameHeader::decode(&h.encode()).unwrap(), h);
}

#[test]
fn the_socket_path_shape_is_pinned() {
    // The major version in the path is what makes an incompatible client fail
    // at `connect` instead of mis-decoding a frame, so the shape of the path is
    // as much a part of the contract as the bytes that travel over it.
    assert_eq!(
        socket_path(Path::new("/run/user/1000"), "default"),
        Path::new("/run/user/1000/artm/0/default.sock")
    );
    assert_eq!(PROTO_MAJOR, 0);
    assert_eq!(MAGIC, *b"ARTM");
}

// ---------------------------------------------------------------------------
// The negotiation mechanism itself.
// ---------------------------------------------------------------------------

/// The guarantee the whole additive-growth story rests on.
///
/// Not "each gated message declares a bit" — that is the easy half, and it is
/// tested in `msg.rs`. This is the other half: for *every* message and *every*
/// bit, a peer that withheld that bit is refused exactly the messages riding it
/// and no others. A mechanism that over-refuses breaks a baseline client; one
/// that under-refuses sends bytes an old peer cannot skip.
#[test]
fn a_peer_that_did_not_negotiate_a_bit_is_never_sent_a_message_that_rides_it() {
    let client_required: Vec<Option<Features>> =
        every_client_msg().iter().map(ClientMsg::required_feature).collect();
    let daemon_required: Vec<Option<Features>> =
        every_daemon_msg().iter().map(DaemonMsg::required_feature).collect();

    for withheld in Features::all().iter() {
        let n = Negotiated {
            features: Features::all() & !withheld,
            codec: Codec::Postcard,
            proto_minor: PROTO_MINOR,
        };
        for (msg, required) in every_client_msg().iter().zip(&client_required) {
            assert_eq!(
                n.allows(*required),
                *required != Some(withheld),
                "withholding {withheld:?} must refuse exactly the messages that \
                 ride it; got the wrong answer for {msg:?}"
            );
        }
        for (msg, required) in every_daemon_msg().iter().zip(&daemon_required) {
            assert_eq!(
                n.allows(*required),
                *required != Some(withheld),
                "withholding {withheld:?} must refuse exactly the messages that \
                 ride it; got the wrong answer for {msg:?}"
            );
        }
    }

    // And the floor: a peer that negotiated nothing at all still gets every
    // ungated message, because attaching must work against a peer that offers
    // nothing.
    let bare = Negotiated { features: Features::empty(), codec: Codec::Postcard, proto_minor: 0 };
    let gated = every_daemon_msg().iter().filter(|m| !bare.allows(m.required_feature())).count();
    assert_eq!(
        gated, 11,
        "Events, Passthrough, Snapshot, ProviderStatus, SessionPaths, AgentList, \
         WorktreeList, WorktreeChanges, DetachedBecause, AgentNotes and AgentTokens \
         are the gated daemon messages"
    );
    assert!(bare.allows(DaemonMsg::Detached.required_feature()));
}

/// `RunControl` is ungated so that interrupting a run works against a peer that
/// offers nothing, which means the restart rung's bit has to follow the
/// *action* rather than the message. Get this wrong in either direction and
/// something breaks quietly: over-gate, and a baseline client can no longer
/// send `^C`; under-gate, and a daemon that never heard of tag 3 reads a
/// restart as whatever it thinks tag 3 is.
#[test]
fn only_the_restart_rung_of_a_run_control_rides_a_feature_bit() {
    for action in every_run_action() {
        let wants = ClientMsg::RunControl { run: run(), action: action.clone() }.required_feature();
        match action {
            RunAction::Restart => assert_eq!(wants, Some(Features::RUN_RESTART), "{action:?}"),
            other => assert_eq!(wants, None, "{other:?} is as old as the message carrying it"),
        }
    }

    // And the consequence, stated as a peer would see it: a daemon that
    // withheld the bit licenses every other action and no restart.
    let old_peer = Negotiated {
        features: Features::all() & !Features::RUN_RESTART,
        codec: Codec::Postcard,
        proto_minor: 7,
    };
    assert!(!old_peer.allows(
        ClientMsg::RunControl { run: run(), action: RunAction::Restart }.required_feature()
    ));
    assert!(old_peer.allows(
        ClientMsg::RunControl { run: run(), action: RunAction::Interrupt }.required_feature()
    ));
    let bare = Negotiated { features: Features::empty(), codec: Codec::Postcard, proto_minor: 0 };
    assert!(
        bare.allows(
            ClientMsg::RunControl { run: run(), action: RunAction::Kill }.required_feature()
        ),
        "killing a run must not need a negotiated feature"
    );
}

/// A subscription is the one message whose *payload* carries a topic bitfield,
/// so a client can ask for a topic it did not negotiate the right to receive.
/// The `EVENTS` bit gates the whole stream, which is what makes that harmless.
#[test]
fn asking_for_a_topic_still_requires_the_events_bit() {
    let wide = Subscription {
        topics: TopicSet::all(),
        since_seq: None,
        filter: EventFilter::default(),
        coalesce_ms: 0,
    };
    assert_eq!(
        ClientMsg::Subscribe(wide).required_feature(),
        Some(Features::EVENTS),
        "no arrangement of topic bits can smuggle an event stream past the \
         feature that gates it"
    );
}

// ---------------------------------------------------------------------------
// Grid delta wire types.
//
// `FrameDelta` carries `artm-grid`'s own types, and those are wire types as much
// as anything in `msg.rs`: a reordered `GridOp` variant or `Cell` field is a
// silent mis-decode for an older peer. Round-tripping cannot catch that, so the
// bytes are pinned here like everything else.
// ---------------------------------------------------------------------------

fn sample_cell() -> artm_grid::Cell {
    artm_grid::Cell {
        text: artm_grid::CellText::from_char('a'),
        fg: artm_grid::Color::indexed(1),
        bg: artm_grid::Color::rgb(1, 2, 3),
        attrs: artm_grid::Attrs::BOLD | artm_grid::Attrs::WIDE,
        extra: 5,
    }
}

fn sample_cursor() -> artm_grid::Cursor {
    artm_grid::Cursor {
        pos: artm_core::Pos::new(3, 2),
        shape: artm_grid::CursorShape::Bar,
        visible: false,
    }
}

fn every_grid_op() -> Vec<artm_grid::GridOp> {
    use artm_grid::GridOp;
    let ops = vec![
        GridOp::Resize(Size::new(80, 24)),
        GridOp::ClearAll,
        GridOp::ScrollRegion { top: 1, bot: 5, n: -2 },
        GridOp::Row { row: 3, col: 4, runs: vec![artm_grid::Run::new(2, sample_cell())] },
        GridOp::Cursor(sample_cursor()),
        GridOp::Modes(artm_grid::ModeFlags::AUTOWRAP | artm_grid::ModeFlags::MOUSE_SGR),
        GridOp::Title("t".to_owned()),
        GridOp::Bell,
    ];
    for op in &ops {
        match op {
            GridOp::Resize(_)
            | GridOp::ClearAll
            | GridOp::ScrollRegion { .. }
            | GridOp::Row { .. }
            | GridOp::Cursor(_)
            | GridOp::Modes(_)
            | GridOp::Title(_)
            | GridOp::Bell => {}
        }
    }
    ops
}

fn every_cursor_shape() -> Vec<artm_grid::CursorShape> {
    use artm_grid::CursorShape;
    let shapes = vec![CursorShape::Block, CursorShape::Underline, CursorShape::Bar];
    for s in &shapes {
        match s {
            CursorShape::Block | CursorShape::Underline | CursorShape::Bar => {}
        }
    }
    shapes
}

#[test]
fn every_grid_op_keeps_its_tag() {
    pin_tags("GridOp", &every_grid_op());
}

#[test]
fn every_cursor_shape_keeps_its_tag() {
    pin_tags("CursorShape", &every_cursor_shape());
}

#[test]
fn a_frame_delta_carrying_every_grid_op_is_pinned() {
    pin(
        &DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane(), artm_grid::GridDelta { base_seq: 7, ops: every_grid_op() })],
            focus: pane(),
        },
        "06010184808080100708005018010201050303030401026101010000020102038101050402030200058101060174078480808010",
    );
}

#[test]
fn a_cell_is_pinned() {
    pin(&sample_cell(), "610101000002010203810105");
}

#[test]
fn every_color_form_is_pinned() {
    pin(&artm_grid::Color::DEFAULT, "00000000");
    pin(&artm_grid::Color::indexed(200), "01c80000");
    pin(&artm_grid::Color::rgb(1, 2, 3), "02010203");
}

#[test]
fn attrs_are_pinned() {
    pin(&artm_grid::Attrs::all(), "ff1f");
    pin(&artm_grid::Attrs::BOLD, "01");
}

#[test]
fn a_cursor_is_pinned() {
    pin(&sample_cursor(), "02030200");
}

#[test]
fn mode_flags_are_pinned() {
    pin(&artm_grid::ModeFlags::all(), "ff1f");
    pin(&artm_grid::ModeFlags::SYNC_OUTPUT, "8010");
}

// ---------------------------------------------------------------------------
// The PROTO_MINOR gate.
//
// A minor records *which* capability arrived, and two branches that both bump
// to the same number lose that silently. This table writes the record down:
// one row per minor, in order, naming the feature bits that minor introduced.
// It is checked against the constants that exist, so
//
// - bumping PROTO_MINOR without adding a row fails (rows != PROTO_MINOR);
// - adding a Features bit without naming the minor it arrived in fails (the
//   union of the rows is no longer `Features::all()`);
// - two branches each adding a row for "their" minor conflict here textually,
//   or, merged blindly, fail on the order or the count;
// - a bit claimed by two minors fails (rows must be disjoint).
//
// Minors 2 and 6 introduced no bit: 2 built artmd, 6 pruned vocabulary. The
// rows were derived from the history of `PROTO_MINOR` in `msg.rs` (log -G on
// the constant's definition), one commit per bump.
// ---------------------------------------------------------------------------

fn minor_history() -> Vec<(u16, Features)> {
    vec![
        (
            1,
            Features::TRUECOLOR
                | Features::MOUSE_SGR
                | Features::KITTY_KBD
                | Features::SYNC_OUTPUT
                | Features::EVENTS
                | Features::PASSTHROUGH
                | Features::SCROLLBACK
                | Features::JSON_CODEC,
        ),
        (2, Features::empty()),
        (3, Features::PROVIDER_CHECK),
        (4, Features::SESSION_PATHS),
        (5, Features::AGENT_STATE | Features::HARNESS_SPAWN),
        (6, Features::empty()),
        (7, Features::WORKTREE_ADMIN),
        (8, Features::RUN_RESTART),
        (9, Features::TABS),
        (10, Features::WORKTREE_CHANGES),
        (11, Features::REPORT_RULES),
        (12, Features::DETACH_REASON),
        (13, Features::AGENT_NOTES),
        (14, Features::AGENT_TOKENS),
        (15, Features::SPAWN_TASK),
        (16, Features::SPAWN_OPTIONS),
    ]
}

#[test]
fn every_minor_names_the_features_it_introduced() {
    let history = minor_history();
    for (i, (minor, _)) in history.iter().enumerate() {
        assert_eq!(
            usize::from(*minor),
            i + 1,
            "minor_history must list minors 1..=PROTO_MINOR in order, one row each"
        );
    }
    assert_eq!(
        history.len(),
        usize::from(PROTO_MINOR),
        "PROTO_MINOR is {PROTO_MINOR} but minor_history has {} rows. A bump needs a row \
         naming what it introduced, and the number is assigned centrally (AGENT.md, \
         'Working in parallel'), not read off the tree.",
        history.len()
    );
    let mut seen = Features::empty();
    for (minor, bits) in &history {
        assert!(
            !seen.intersects(*bits),
            "minor {minor} claims {bits:?}, part of which an earlier minor already introduced"
        );
        seen |= *bits;
    }
    assert_eq!(
        seen,
        Features::all(),
        "a Features bit exists that no minor introduced: add it to the row of the minor \
         it arrived in"
    );
}
