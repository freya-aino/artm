//! Telling a multiplexer what this agent is doing, when there is one to tell.
//!
//! The harness is the only thing that knows whether its agent is working,
//! waiting on a person, or done, so it is the only thing asked — that is
//! [ADR-0036](../../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one),
//! and this module is artm's own harness holding up its end of it. A foreign
//! harness does the same thing with three lines of shell calling
//! `artm agent waiting`; this one speaks the protocol itself, which is what
//! `report = "native"` means in a `[[harness]]` entry.
//!
//! Three decisions shape what is here.
//!
//! - **Outside artm every call is a no-op.** `artm-agent` run in a bare
//!   terminal must work, and a harness that failed because nothing was
//!   listening would be a harness you could not debug. The token in
//!   [`artm_proto::AGENT_ENV`] is how it knows: the daemon exports it into
//!   every pane it spawns, and nothing else does.
//! - **A report is a connection, not a session.** Connect, handshake, send
//!   one message, hang up. A transition happens a handful of times in a run,
//!   so the cost is nothing, and the alternative — holding a socket open for
//!   the length of a run — means handling its death, its backpressure and its
//!   reconnection in a program whose job is to talk to a model. The reply is
//!   read because the daemon answers with the agent as it recorded it, and a
//!   report that got no answer is one a harness cannot tell from a report that
//!   was dropped.
//! - **A failed report never stops the agent.** It is returned, logged by the
//!   caller, and that is all: the model is mid-turn and the user's work does
//!   not depend on a multiplexer being reachable.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use artm_core::{Error, Result, TaskState};
use artm_proto::frame::{FrameHeader, FrameReader};
use artm_proto::{AgentReport, ClientMsg, Codec, DaemonMsg, Features, MessageCodec, PostcardCodec};

/// How long a report waits for the daemon before giving up.
///
/// Short on purpose: nothing the user is doing depends on this, and a harness
/// that hung because a daemon was wedged would turn somebody else's bug into
/// its own.
const TIMEOUT: Duration = Duration::from_secs(2);

/// What this build tells the daemon it is.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A way to tell a multiplexer what this agent is doing.
#[derive(Debug, Clone)]
pub struct Reporter {
    /// `None` when this process is not running inside an artm pane, which
    /// makes every report a no-op.
    token: Option<String>,
    socket: PathBuf,
}

impl Reporter {
    /// Read the environment the daemon exports into its panes.
    ///
    /// The socket is named separately because the pane's environment does not
    /// carry it: `ARTM_SESSION` is the *session's* name, and a daemon's socket
    /// is named by its own `--session` flag. They are the same word in every
    /// ordinary setup and `--artm-socket` is the way out of the rest, which is
    /// the same wart `artm`'s own `--session` has and is recorded there.
    #[must_use]
    pub fn from_env(runtime_dir: &Path, socket_name: &str) -> Self {
        let token = std::env::var(artm_proto::AGENT_ENV)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        Self { token, socket: artm_proto::socket_path(runtime_dir, socket_name) }
    }

    /// A reporter that will never report, for a standalone run.
    #[must_use]
    pub fn detached() -> Self {
        Self { token: None, socket: PathBuf::new() }
    }

    /// Whether there is a multiplexer to report to.
    #[must_use]
    pub const fn is_inside_artm(&self) -> bool {
        self.token.is_some()
    }

    /// Tell the multiplexer where this agent has got to.
    ///
    /// `Ok(false)` means there was nobody to tell, which is not a failure.
    pub fn report(&self, report: &AgentReport) -> Result<bool> {
        let Some(token) = &self.token else { return Ok(false) };
        let mut sock = UnixStream::connect(&self.socket).map_err(Error::Io)?;
        sock.set_read_timeout(Some(TIMEOUT)).map_err(Error::Io)?;
        sock.set_write_timeout(Some(TIMEOUT)).map_err(Error::Io)?;

        let codec = PostcardCodec;
        send(
            &mut sock,
            &codec,
            &artm_proto::handshake::hello(Codec::Postcard, features(), VERSION),
        )?;
        let reply: DaemonMsg = recv(&mut sock, &codec)?;
        let negotiated = artm_proto::handshake::finish(&reply, Codec::Postcard, features())?;
        if !negotiated.features.contains(Features::AGENT_STATE) {
            return Err(Error::Unsupported(
                "this daemon does not understand agent state reports, so it cannot be told what \
                 this agent is doing"
                    .to_owned(),
            ));
        }

        send(
            &mut sock,
            &codec,
            &ClientMsg::ReportAgentState { token: token.clone(), report: report.clone() },
        )?;
        // The daemon answers with the agent as it recorded it. Read it, because
        // a report that got no answer is one this harness cannot tell from a
        // report that went nowhere.
        match recv(&mut sock, &codec)? {
            DaemonMsg::AgentList(_) => Ok(true),
            DaemonMsg::Error { code, text } => Err(Error::Unsupported(format!(
                "the multiplexer refused the report: {text} ({code:?})"
            ))),
            other => Err(Error::protocol(format!(
                "the multiplexer answered a report with {}",
                variant(&other)
            ))),
        }
    }
}

/// What a harness asks for, which is the least it can do its job with.
///
/// Not `Features::client_default()`: this is not a client that draws anything.
/// It needs the agent vocabulary and nothing else, and asking for less is how a
/// reader of the handshake can tell what a reporter is for.
fn features() -> Features {
    Features::AGENT_STATE
}

/// The report for one state, with the harness's own name on it.
///
/// `Confidence::Certain` always, and that is the whole difference between this
/// harness and a shim: artm's own agent is *told* what it is doing by the model
/// it is driving — `ask_user` was called, or `finish` was — where a shim reads
/// somebody else's output and guesses. A `Medium` from here would be a lie in
/// the humble direction.
#[must_use]
pub fn state(state: TaskState, note: Option<String>) -> AgentReport {
    AgentReport { state, confidence: artm_core::Confidence::Certain, note, label: None }
}

fn send<M: serde::Serialize>(sock: &mut UnixStream, codec: &PostcardCodec, msg: &M) -> Result<()> {
    let mut payload = Vec::new();
    codec.encode(msg, &mut payload)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| Error::protocol("a report does not fit in a frame".to_owned()))?;
    let header = FrameHeader::new(len, Codec::Postcard);
    sock.write_all(&header.encode()).map_err(Error::Io)?;
    sock.write_all(&payload).map_err(Error::Io)?;
    sock.flush().map_err(Error::Io)
}

fn recv<M: serde::de::DeserializeOwned>(sock: &mut UnixStream, codec: &PostcardCodec) -> Result<M> {
    let mut reader = FrameReader::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some((_, payload)) = reader.next_frame()? {
            return codec.decode(&payload);
        }
        let n = sock.read(&mut buf).map_err(Error::Io)?;
        if n == 0 {
            return Err(Error::protocol(
                "the multiplexer hung up before answering the report".to_owned(),
            ));
        }
        reader.feed(&buf[..n]);
    }
}

/// A daemon message's name, for an error that must not print a pane's contents.
const fn variant(msg: &DaemonMsg) -> &'static str {
    match msg {
        DaemonMsg::HelloOk { .. } => "HelloOk",
        DaemonMsg::HelloErr { .. } => "HelloErr",
        DaemonMsg::Pong { .. } => "Pong",
        DaemonMsg::SessionList(_) => "SessionList",
        DaemonMsg::SessionPaths(_) => "SessionPaths",
        DaemonMsg::AgentList(_) => "AgentList",
        DaemonMsg::WorktreeList { .. } => "WorktreeList",
        DaemonMsg::WorktreeChanges(_) => "WorktreeChanges",
        DaemonMsg::Attached { .. } => "Attached",
        DaemonMsg::Detached => "Detached",
        DaemonMsg::DetachedBecause { .. } => "DetachedBecause",
        DaemonMsg::FrameDelta { .. } => "FrameDelta",
        DaemonMsg::Snapshot { .. } => "Snapshot",
        DaemonMsg::Passthrough { .. } => "Passthrough",
        DaemonMsg::PaneTitle { .. } => "PaneTitle",
        DaemonMsg::PaneBell { .. } => "PaneBell",
        DaemonMsg::PaneExit { .. } => "PaneExit",
        DaemonMsg::Events(_) => "Events",
        DaemonMsg::WaitResult { .. } => "WaitResult",
        DaemonMsg::ProviderStatus(_) => "ProviderStatus",
        DaemonMsg::Error { .. } => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The property a standalone run depends on: with nothing listening, a
    /// report is a no-op rather than an error.
    #[test]
    fn a_detached_harness_reports_nothing_and_says_so() {
        let r = Reporter::detached();
        assert!(!r.is_inside_artm());
        assert!(
            !r.report(&state(TaskState::Working, None)).expect("a no-op is not a failure"),
            "there was nobody to tell, and that is not a failure"
        );
    }

    /// artm's own harness is told what it is doing by the model it drives, so
    /// it never reports a maybe. A shim that read somebody else's output does,
    /// and that difference is the one `Confidence` exists to carry.
    #[test]
    fn this_harness_always_reports_a_certainty() {
        for s in [TaskState::Working, TaskState::AwaitingInput, TaskState::Finished] {
            let r = state(s, Some("why".to_owned()));
            assert_eq!(r.state, s);
            assert_eq!(r.confidence, artm_core::Confidence::Certain);
            assert_eq!(r.note.as_deref(), Some("why"));
        }
    }

    /// A reporter asks for the one feature it needs, so a reader of the
    /// handshake can tell a harness from a multiplexer.
    #[test]
    fn a_reporter_negotiates_the_agent_vocabulary_and_nothing_else() {
        assert_eq!(features(), Features::AGENT_STATE);
        assert!(!features().contains(Features::EVENTS), "a harness draws nothing");
        assert!(!features().contains(Features::HARNESS_SPAWN), "and starts nothing");
    }

    #[test]
    fn the_socket_is_the_one_the_daemon_listens_on() {
        let r = Reporter::from_env(Path::new("/run/user/1000"), "default");
        assert!(r.socket.ends_with("default.sock"), "{:?} must be the daemon's own path", r.socket);
        assert!(r.socket.starts_with("/run/user/1000/artm"), "{:?}", r.socket);
    }
}
