//! Scenes of `artm attach`: the workbench, its sidebar, and the overlays drawn
//! over it.
//!
//! **The real client, against a scripted daemon.** An [`artm::Attachment`] is
//! built over [`artm::loopback`], the handshake is answered out of
//! `artm-proto`'s own `accept`, and the daemon's side of an attach is said by a
//! [`artm::Peer`]: the session, its panes' contents, the agents in it and the
//! events that put them in their states. The keys that open an overlay are
//! typed into the loop through a [`Driver`] the way a terminal would send them,
//! and the frame is the painter's own front buffer. Nothing here draws.
//!
//! The same pipeline `artm`'s own tests drive, so a scene that is wrong here is
//! a screen that is wrong.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use artm::{Attachment, Client, Driver, Loopback, Peer, TermCaps, Wake, loopback};
use artm_core::{
    Confidence, Key as _, PaneId, Rect, Result, RunId, SessionId, Size, TaskState, Urgency,
    WindowId, WorkspaceId,
};
use artm_grid::{Grid, Limits};
use artm_proto::event::Reason;
use artm_proto::{
    AgentSummary, AnyCodec, DaemonMsg, Event, Features, PaneSummary, Payload, RunEvent,
    SessionPath, SessionSnapshot, SessionSummary,
};
use artm_term::Screen;

use crate::theme::Theme;

/// What is open over the workbench.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Over {
    /// Nothing: the sidebar and the agent it has selected.
    Nothing,
    /// The key menu, `<C-Space> ?`.
    Keys,
    /// The dashboard, `<C-Space> D`.
    Dashboard,
    /// A note, as the toast over the view: `<C-Space> }` with no agent in a
    /// worktree, which the client answers by saying so.
    Toast,
    /// The sidebar's cursor on an agent in the other project, walked there
    /// with `<C-Space> h` and `j`: what the view says while the client
    /// switches to that agent's project.
    Elsewhere,
}

/// A terminal that types a script and then says nothing, and is always
/// ready on the wire so every pass reads what the peer said.
///
/// Says nothing rather than closing: a zero-byte read is a terminal that has
/// gone, and the loop would detach.
#[derive(Debug)]
struct Typist {
    keys: VecDeque<Vec<u8>>,
    size: Size,
    /// A resize still to report: the picture's size, when it is smaller than
    /// the client will attach at.
    shrink: bool,
}

impl Driver for Typist {
    fn wait(&mut self, _timeout: Duration) -> Result<Wake> {
        let resized = std::mem::take(&mut self.shrink);
        Ok(Wake { input: !self.keys.is_empty(), wire: true, resized })
    }

    fn read_input(&mut self, buf: &mut [u8]) -> Result<usize> {
        let Some(next) = self.keys.pop_front() else { return Ok(0) };
        let n = next.len().min(buf.len());
        buf[..n].copy_from_slice(&next[..n]);
        Ok(n)
    }

    fn screen_size(&mut self) -> Option<Size> {
        Some(self.size)
    }
}

/// One agent in the scene: its label, the state it is in, and how long ago it
/// started.
struct Agent {
    label: &'static str,
    state: TaskState,
    minutes: u64,
    /// What it has read and written, in tokens; `None` for a harness that
    /// does not count, which the dashboard draws as an empty cell.
    tokens: Option<(u64, u64)>,
}

/// The agents in the attached project, one in every state a person needs to
/// tell apart at a glance, and the pane each is in.
const HERE: [Agent; 4] = [
    Agent {
        label: "fix the flaky compositor test",
        state: TaskState::AwaitingInput,
        // The longest-waiting, so it is first in the inbox (oldest first) and
        // the view opens on it.
        minutes: 95,
        tokens: Some((96_400, 7_250)),
    },
    Agent {
        label: "port the parser to winnow",
        state: TaskState::Working,
        minutes: 34,
        tokens: Some((412_000, 31_800)),
    },
    Agent {
        label: "write the attach guide",
        state: TaskState::Finished,
        minutes: 51,
        tokens: Some((58_100, 12_400)),
    },
    Agent {
        label: "bump the lockfile",
        state: TaskState::Failed,
        minutes: 75,
        tokens: Some((8_300, 940)),
    },
];

/// The agents in a second project, so the sidebar has two headings.
const THERE: [Agent; 2] = [
    Agent {
        label: "tidy the landing page",
        state: TaskState::Working,
        minutes: 8,
        tokens: Some((21_700, 3_100)),
    },
    Agent { label: "check the broken links", state: TaskState::Idle, minutes: 26, tokens: None },
];

fn session(n: u32) -> SessionId {
    SessionId::from_parts(n, 1)
}

fn pane_id(n: u32) -> PaneId {
    PaneId::from_parts(n, 1)
}

fn run_id(n: u32) -> RunId {
    RunId::from_parts(n, 1)
}

fn summary(n: u32, name: &str, panes: u32) -> SessionSummary {
    SessionSummary {
        id: session(n),
        name: name.to_owned(),
        workspace: WorkspaceId::from_parts(n, 1),
        worktree: None,
        panes,
        windows: 1,
        attached: u32::from(n == 1),
        run_states: Vec::new(),
        created_ms: 0,
        last_activity_ms: 0,
        memory_bytes: 0,
    }
}

fn pane(n: u32, run: Option<RunId>, title: &str) -> PaneSummary {
    PaneSummary {
        id: pane_id(n),
        window: WindowId::from_parts(0, 1),
        title: title.to_owned(),
        size: Size::new(80, 30),
        rect: Rect::new(0, 0, 80, 30),
        run,
        state: None,
        exited: None,
    }
}

/// A pane's screen, as the daemon would send it.
fn screen_of(text: &str) -> artm_grid::Snapshot {
    let size = Size::new(80, 30);
    let mut g = Grid::new(size, Limits::tiny());
    g.feed(text.replace('\n', "\r\n").as_bytes());
    g.snapshot(artm_core::Region::viewport(size))
}

/// What the waiting agent's pane shows: an agent asking.
const ASKING: &str = "\x1b[1m? the agent is asking\x1b[0m\n\
\n\
The test fails one run in twenty. The diff assumes a blank row\n\
terminates; with a wide glyph at the edge it does not.\n\
\n\
\x1b[1mShall I pin the seed and fix the diff, or only fix the diff?\x1b[0m\n\
\n\
  1. Pin the seed and fix the diff\n\
  2. Only fix the diff\n";

/// A folder with a `.git` saying it is on `branch`, so the project heading
/// names a branch the way it does for a real repository. Under the system's
/// temporary directory, and rewritten when it is not already right: the scene
/// is a picture of the client, and the client reads the branch from disk.
fn project_dir(name: &str, branch: &str) -> String {
    let dir = std::env::temp_dir().join("artm-paint-projects").join(name);
    let git = dir.join(".git");
    let _ = std::fs::create_dir_all(&git);
    // Atomically, by rename: every scene shares this folder, tests compose
    // scenes in parallel, and a plain `fs::write` truncates first -- so a
    // client reading `HEAD` in that moment saw an empty file and drew no
    // branch, which failed CI one run in many.
    let head = format!("ref: refs/heads/{branch}\n");
    if std::fs::read_to_string(git.join("HEAD")).ok().as_deref() != Some(head.as_str()) {
        let tmp =
            git.join(format!("HEAD.{}.{:?}", std::process::id(), std::thread::current().id()));
        if std::fs::write(&tmp, &head).is_ok() {
            let _ = std::fs::rename(&tmp, git.join("HEAD"));
        }
    }
    dir.display().to_string()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The events that make a run exist, `minutes` ago, and put it in `state`.
fn lived(seq: u64, run: RunId, pane: PaneId, agent: &Agent) -> [Event; 2] {
    let start = now_ms().saturating_sub(agent.minutes * 60_000);
    let reason = if agent.state == TaskState::AwaitingInput {
        Reason::ModelAsked
    } else {
        Reason::HarnessReported { detail: None }
    };
    [
        Event {
            seq,
            ts_ms: start,
            payload: Payload::Run(RunEvent::Started {
                run,
                pane,
                label: Some(agent.label.to_owned()),
                worktree: None,
            }),
        },
        Event {
            seq: seq + 1,
            ts_ms: start + 60_000,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from: TaskState::Starting,
                to: agent.state,
                confidence: Confidence::Certain,
                urgency: if agent.state == TaskState::AwaitingInput {
                    Urgency::High
                } else {
                    Urgency::Low
                },
                reason,
                duration_in_prev_ms: 60_000,
            }),
        },
    ]
}

fn agent_summary(n: u32, s: u32, pane: PaneId, agent: &Agent) -> AgentSummary {
    AgentSummary {
        session: session(s),
        pane,
        run: run_id(n),
        label: Some(agent.label.to_owned()),
        harness: Some("artm-agent".to_owned()),
        state: agent.state,
        confidence: Confidence::Certain,
        exit_code: (agent.state == TaskState::Failed).then_some(1),
        worktree: None,
    }
}

/// Attach, say the daemon's side of it, type `over`'s keys, and take the
/// frame.
pub(crate) fn compose(size: Size, theme: Theme, over: Over) -> std::result::Result<Screen, String> {
    let fail = |what: &str, e: artm_core::Error| format!("{what}: {e}");
    let (end, mut peer): (Loopback, Peer) = loopback();
    let mut client = Client::new(end, AnyCodec::default());
    client.offer(Features::client_default()).map_err(|e| fail("offer", e))?;
    let hello = peer.expect_one().map_err(|e| fail("hello", e))?;
    peer.answer_hello(&hello, Features::daemon_default(), true, false)
        .map_err(|e| fail("answer", e))?;
    client.settle().map_err(|e| fail("settle", e))?;

    // This project: a shell, and an agent in every state.
    let mut panes = vec![pane(0, None, "shell")];
    for (i, agent) in HERE.iter().enumerate() {
        let n = u32::try_from(i).unwrap_or(0) + 1;
        panes.push(pane(n, Some(run_id(n)), agent.label));
    }
    let count = u32::try_from(panes.len()).unwrap_or(0);
    // The waiting agent is where the view opens: the client puts the cursor
    // on the oldest entry of the inbox, and the fixture makes it that.
    let snapshot = SessionSnapshot {
        summary: summary(1, "artm", count),
        panes,
        focus: pane_id(1),
        active_window: WindowId::from_parts(0, 1),
    };
    let say = |peer: &mut Peer, msg: DaemonMsg| peer.say(&msg).map_err(|e| fail("say", e));
    say(&mut peer, DaemonMsg::Attached { session: Box::new(snapshot), epoch: 1 })?;
    say(&mut peer, DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(screen_of("$ ")) })?;
    say(&mut peer, DaemonMsg::Snapshot { pane: pane_id(1), grid: Box::new(screen_of(ASKING)) })?;

    let mut loaded = artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
        "/nonexistent/artm-paint",
    )))
    .load()
    .map_err(|e| format!("the default configuration: {e}"))?;
    // Nothing in a picture may run a clipboard helper.
    loaded.config.ui.clipboard = artm_config::schema::ClipboardMode::Osc52;
    let caps = TermCaps { unicode: true, truecolor: true, ..TermCaps::minimal() };
    // A terminal below the layout's minimum cannot be attached at -- `artm
    // attach` refuses it -- but one that shrinks under an attached client
    // gets the client's own "too small" frame. So a narrow picture attaches
    // at the minimum and then reports the size it is, as a resize.
    let least = Size::new(
        size.cols.max(artm::workbench::MIN_COLS),
        size.rows.max(artm::workbench::MIN_ROWS),
    );
    let mut a = Attachment::new(client, &loaded, least, caps);
    a.attach(None, false).map_err(|e| fail("attach", e))?;

    // The listings the client asks for once attached, answered.
    let mut agents = Vec::new();
    let mut events = Vec::new();
    for (i, agent) in HERE.iter().enumerate() {
        let n = u32::try_from(i).unwrap_or(0) + 1;
        agents.push(agent_summary(n, 1, pane_id(n), agent));
        events.extend(lived(u64::from(n) * 2, run_id(n), pane_id(n), agent));
    }
    for (i, agent) in THERE.iter().enumerate() {
        let n = u32::try_from(i).unwrap_or(0) + 11;
        agents.push(agent_summary(n, 2, pane_id(n), agent));
        events.extend(lived(u64::from(n) * 2, run_id(n), pane_id(n), agent));
    }
    say(&mut peer, DaemonMsg::SessionList(vec![summary(1, "artm", 5), summary(2, "website", 2)]))?;
    say(
        &mut peer,
        DaemonMsg::SessionPaths(vec![
            SessionPath { session: session(1), cwd: project_dir("artm", "fix-attach-sidebar") },
            SessionPath { session: session(2), cwd: project_dir("website", "main") },
        ]),
    )?;
    // The events first: a run's `Started` makes its roster row, and the
    // listing then says which project each row is in.
    say(&mut peer, DaemonMsg::Events(events))?;
    say(&mut peer, DaemonMsg::AgentList(agents))?;
    // What each counting agent has spent, as the daemon answers the client's
    // `ListAgentTokens`.
    let tokens = HERE
        .iter()
        .zip(1..)
        .chain(THERE.iter().zip(11..))
        .filter_map(|(agent, n)| {
            agent.tokens.map(|(input, output)| artm_proto::RunTokens {
                run: run_id(n),
                tokens: artm_proto::TokenCount { input, cached: 0, output },
            })
        })
        .collect();
    say(&mut peer, DaemonMsg::AgentTokens(tokens))?;

    // The terminal says how dark it is first, as a real one answers the
    // client's probe; then the keys.
    let report = match theme.appearance() {
        artm_term::Appearance::Light => b"\x1b[?997;2n".to_vec(),
        _ => b"\x1b[?997;1n".to_vec(),
    };
    let mut keys = VecDeque::from([report]);
    match over {
        Over::Nothing => {}
        Over::Keys => keys.push_back(b"\x00?".to_vec()),
        Over::Dashboard => keys.push_back(b"\x00D".to_vec()),
        Over::Toast => keys.push_back(b"\x00}".to_vec()),
        // From the waiting agent: past this project's three other agents and
        // its shell, onto the other project's first agent. Its project's row
        // is a heading the cursor does not stop on.
        Over::Elsewhere => {
            keys.push_back(b"\x00h".to_vec());
            keys.push_back(b"jjjjj".to_vec());
        }
    }
    let mut driver = Typist { keys, size, shrink: least != size };
    let mut backend = artm::NullBackend::new(size);
    // Enough passes for every message and key to land and the last change to
    // be drawn: one per key, and a few for the wire.
    for _ in 0..6 {
        if a.step(&mut driver, &mut backend).map_err(|e| fail("step", e))?.is_some() {
            return Err("the attachment ended before the frame was drawn".to_owned());
        }
    }
    Ok(a.painter().screen().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(over: Over) -> String {
        let size = Size::new(120, 34);
        let screen = compose(size, Theme::Dark, over).expect("the scene composes");
        (0..size.rows)
            .map(|r| {
                (0..size.cols)
                    .map(|c| screen.get(c, r).and_then(|x| x.text.as_char()).unwrap_or(' '))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The sidebar shows both projects, with their branches, and an agent in
    /// every state the fixture puts one in -- grouped under the right project,
    /// which is the part a scripted daemon could easily get wrong.
    #[test]
    fn the_sidebar_scene_has_every_state_under_its_project() {
        let screen = text(Over::Nothing);
        assert!(screen.contains("2 projects"), "{screen}");
        assert!(screen.contains("fix-attach-sidebar"), "the branch, read from disk: {screen}");
        assert!(!screen.contains("elsewhere"), "every agent found its project: {screen}");
        // `◆` and not `✓` for the finished agent: nobody has looked at it yet.
        for glyph in ['\u{25d0}', '\u{25cf}', '\u{25c6}', '\u{2717}', '\u{25cb}'] {
            assert!(screen.contains(glyph), "{glyph} missing: {screen}");
        }
        assert!(screen.contains("the agent is asking"), "the view is the waiting agent: {screen}");
    }

    /// The overlays open from the keys a person types.
    #[test]
    fn the_overlay_scenes_open_from_their_keys() {
        let keys = text(Over::Keys);
        assert!(keys.contains("keys"), "{keys}");
        assert!(keys.contains("Agents"), "the menu's groups: {keys}");
        let dash = text(Over::Dashboard);
        assert!(dash.contains("dashboard"), "{dash}");
        assert!(dash.contains("6 runs"), "every agent in both projects: {dash}");
        assert!(dash.contains("website"), "{dash}");
    }

    /// The keys reach the other project's agent, and the view is titled
    /// after it rather than `view`. The client has asked to attach there,
    /// and the scripted daemon never answers, so the view says it is
    /// switching.
    #[test]
    fn the_elsewhere_scene_titles_the_view_after_the_other_projects_agent() {
        let screen = text(Over::Elsewhere);
        assert!(screen.contains("tidy the landing page · website · working"), "{screen}");
        assert!(screen.contains("switching to this agent's project"), "{screen}");
        assert!(screen.contains("21k in 3.1k out"), "what it has spent: {screen}");
    }
}
