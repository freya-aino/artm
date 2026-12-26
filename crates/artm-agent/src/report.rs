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
//! - **A report never blocks the interface.** The loop runs on the same
//!   thread as the keyboard, so [`Reporter::report_later`] hands the
//!   connection to a worker thread of the reporter's own, one report at a
//!   time and in order -- a state that overtook the one before it would leave
//!   the multiplexer showing the older one. Every step of it is bounded by
//!   `TIMEOUT`, the connect included: a daemon wedged with a full listen
//!   queue used to freeze the chat for as long as it stayed wedged.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use artm_core::{Error, Result, TaskState};
use artm_proto::frame::{FrameHeader, FrameReader};
use artm_proto::{
    AgentReport, ClientMsg, Codec, DaemonMsg, Features, MessageCodec, PostcardCodec, TokenCount,
};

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
    /// How long each step of a report may take. [`TIMEOUT`], but for tests.
    timeout: Duration,
    /// The worker [`Self::report_later`] hands reports to, started on first
    /// use and ended when the last clone of this reporter is dropped.
    worker: Arc<Mutex<Option<mpsc::Sender<Job>>>>,
    /// What this agent has spent so far, sent ahead of each state report.
    /// See [`Self::set_tokens`].
    tokens: Arc<Mutex<Option<TokenCount>>>,
}

/// One report, waiting for the worker.
type Job = Box<dyn FnOnce() + Send>;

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
        Self::new(token, artm_proto::socket_path(runtime_dir, socket_name))
    }

    /// A reporter that will never report, for a standalone run.
    #[must_use]
    pub fn detached() -> Self {
        Self::new(None, PathBuf::new())
    }

    fn new(token: Option<String>, socket: PathBuf) -> Self {
        Self { token, socket, timeout: TIMEOUT, worker: Arc::default(), tokens: Arc::default() }
    }

    /// Note what this agent has spent so far, in total.
    ///
    /// Not sent by itself: it goes ahead of the next state report, on the same
    /// connection, so the count is current when the state change that ends a
    /// turn is published -- which is when a client asks for it. A connection
    /// per turn for the count alone would be the storm `announce` is careful
    /// not to start.
    pub fn set_tokens(&self, tokens: TokenCount) {
        *self.tokens.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tokens);
    }

    /// The count as it stands, read when a report is sent rather than when it
    /// was handed over, so a queued report carries the latest.
    fn tokens(&self) -> Option<TokenCount> {
        *self.tokens.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tell the multiplexer, without waiting for it.
    ///
    /// The report is sent from the reporter's own thread, after every report
    /// handed over before it, and `failed` is called there with the error if
    /// it does not arrive. Outside artm it is dropped at once, as
    /// [`Self::report`] would answer it.
    pub fn report_later(&self, report: AgentReport, failed: impl FnOnce(Error) + Send + 'static) {
        let Some(token) = self.token.clone() else { return };
        let (socket, timeout) = (self.socket.clone(), self.timeout);
        let this = self.clone();
        let job: Job = Box::new(move || {
            if let Err(e) = deliver(&token, &socket, timeout, &report, this.tokens()) {
                failed(e);
            }
        });
        let mut worker = self.worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let job = match worker.as_ref() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                // The thread has gone, which only a panic in a report does:
                // start another.
                Err(mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("artm-report".to_owned()).spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        match spawned {
            Ok(_) => {
                // A fresh channel to a fresh thread cannot refuse.
                let _ = tx.send(job);
                *worker = Some(tx);
            }
            // No thread, no report: said, as any other failed report is. The
            // job is dropped unrun rather than run here, on the thread this
            // exists to keep free.
            Err(e) => {
                drop(job);
                tracing::warn!(error = %e, "could not start the report thread");
            }
        }
    }

    /// Whether there is a multiplexer to report to.
    #[must_use]
    pub const fn is_inside_artm(&self) -> bool {
        self.token.is_some()
    }

    /// Tell the multiplexer where this agent has got to.
    ///
    /// `Ok(false)` means there was nobody to tell, which is not a failure.
    ///
    /// Blocks for up to a few `TIMEOUT`s; on the interface's thread, use
    /// [`Self::report_later`].
    pub fn report(&self, report: &AgentReport) -> Result<bool> {
        let Some(token) = &self.token else { return Ok(false) };
        deliver(token, &self.socket, self.timeout, report, self.tokens()).map(|()| true)
    }
}

/// Connect to `path`, giving up after `timeout`.
///
/// `UnixStream::connect` has no timeout, and a listener whose queue is full
/// makes it block until the daemon gets round to accepting -- which for a
/// wedged daemon is never. So the socket is made non-blocking for the connect
/// and put back afterwards.
fn connect(path: &Path, timeout: Duration) -> Result<UnixStream> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    let io = |e: Errno| Error::Io(std::io::Error::from(e));
    let timed_out = || {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("the multiplexer at {} did not take the connection", path.display()),
        ))
    };
    let deadline = Instant::now() + timeout;
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(io)?;
    let addr = SocketAddrUnix::new(path).map_err(io)?;
    loop {
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => break,
            // A full queue: a Unix socket says so rather than connecting in
            // the background, so it is asked again until the deadline.
            Err(Errno::AGAIN) => {
                if Instant::now() >= deadline {
                    return Err(timed_out());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(Errno::INPROGRESS) => {
                let left = deadline.saturating_duration_since(Instant::now());
                let ts = Timespec {
                    tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                    tv_nsec: i64::from(left.subsec_nanos()),
                };
                let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                match poll(&mut fds, Some(&ts)) {
                    Ok(0) => return Err(timed_out()),
                    Ok(_) => {}
                    Err(e) => return Err(io(e)),
                }
                rustix::net::sockopt::socket_error(&fd).map_err(io)?.map_err(io)?;
                break;
            }
            Err(Errno::INTR) => {}
            Err(e) => return Err(io(e)),
        }
    }
    rustix::io::ioctl_fionbio(&fd, false).map_err(io)?;
    Ok(UnixStream::from(fd))
}

/// One report, start to finish: connect, handshake, send, read the answer.
fn deliver(
    token: &str,
    socket: &Path,
    timeout: Duration,
    report: &AgentReport,
    tokens: Option<TokenCount>,
) -> Result<()> {
    {
        let token = token.to_owned();
        let mut sock = connect(socket, timeout)?;
        sock.set_read_timeout(Some(timeout)).map_err(Error::Io)?;
        sock.set_write_timeout(Some(timeout)).map_err(Error::Io)?;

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

        // The count first, so it is recorded before the state change it
        // belongs to is published. Only to a daemon that agreed to the
        // vocabulary, and its answer is read and let go: a count refused --
        // the first report from a pane makes the run it would be counted
        // against -- is no reason not to send the state.
        if let Some(tokens) = tokens
            && negotiated.features.contains(Features::AGENT_TOKENS)
        {
            send(
                &mut sock,
                &codec,
                &ClientMsg::ReportAgentTokens { token: token.clone(), tokens },
            )?;
            let _: DaemonMsg = recv(&mut sock, &codec)?;
        }
        send(&mut sock, &codec, &ClientMsg::ReportAgentState { token, report: report.clone() })?;
        // The daemon answers with the agent as it recorded it. Read it, because
        // a report that got no answer is one this harness cannot tell from a
        // report that went nowhere.
        match recv(&mut sock, &codec)? {
            DaemonMsg::AgentList(_) => Ok(()),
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
    Features::AGENT_STATE.union(Features::AGENT_TOKENS)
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

/// What to tell the multiplexer when what setup is waiting on changes from
/// `was` to `now`, or `None` when it has not changed.
///
/// Before a run exists nothing else reports for this agent, so the daemon
/// would go on counting a pane that is waiting on a vendor as `starting` --
/// busy, in the sidebar, the dashboard and the waiting count alike. So while
/// something is missing this is `AwaitingInput`, with what is missing as the
/// note the sidebar shows; and once nothing is, it is `Starting` again, the
/// state an agent with no objective yet is in, until the run reports its own.
#[must_use]
pub fn setup(was: Option<&str>, now: Option<&str>) -> Option<AgentReport> {
    if was == now {
        return None;
    }
    Some(match now {
        Some(need) => state(TaskState::AwaitingInput, Some(need.to_owned())),
        None => state(TaskState::Starting, None),
    })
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
        DaemonMsg::AgentNotes(_) => "AgentNotes",
        DaemonMsg::AgentTokens(_) => "AgentTokens",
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

    /// An agent waiting on a vendor is waiting, said once, with what it is
    /// waiting on; when the choice is made it is starting again; and nothing
    /// is sent for a frame that changed nothing.
    #[test]
    fn setup_is_reported_as_waiting_with_what_is_missing() {
        assert_eq!(setup(None, None), None, "nothing missing and nothing said");
        let r = setup(None, Some("needs a vendor")).expect("a change");
        assert_eq!(r.state, TaskState::AwaitingInput);
        assert_eq!(r.note.as_deref(), Some("needs a vendor"));
        assert_eq!(setup(Some("needs a vendor"), Some("needs a vendor")), None);
        let r = setup(Some("needs a vendor"), Some("needs a key")).expect("a new need");
        assert_eq!((r.state, r.note.as_deref()), (TaskState::AwaitingInput, Some("needs a key")));
        let r = setup(Some("needs a key"), None).expect("the choice was made");
        assert_eq!((r.state, r.note), (TaskState::Starting, None));
    }

    /// A reporter asks for the one feature it needs, so a reader of the
    /// handshake can tell a harness from a multiplexer.
    #[test]
    fn a_reporter_negotiates_the_agent_vocabulary_and_nothing_else() {
        assert_eq!(features(), Features::AGENT_STATE | Features::AGENT_TOKENS);
        assert!(!features().contains(Features::EVENTS), "a harness draws nothing");
        assert!(!features().contains(Features::HARNESS_SPAWN), "and starts nothing");
    }

    /// A report handed to the worker returns at once whatever the daemon is
    /// doing -- here, accepting the connection and then never answering -- and
    /// the failure arrives afterwards, bounded by the timeout.
    #[test]
    fn a_wedged_daemon_never_holds_up_the_caller() {
        let dir = std::env::temp_dir().join(format!(
            "artm-agent-report-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("wedged.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");

        let mut r = Reporter::new(Some("token".to_owned()), path.clone());
        r.timeout = Duration::from_millis(200);
        let (tx, rx) = mpsc::channel();
        let began = Instant::now();
        for s in [TaskState::Working, TaskState::AwaitingInput] {
            let tx = tx.clone();
            r.report_later(state(s, None), move |e| {
                let _ = tx.send((s, e.to_string()));
            });
        }
        assert!(began.elapsed() < Duration::from_millis(150), "it did not wait for the daemon");
        // Failed in the order they were handed over.
        let first = rx.recv_timeout(Duration::from_secs(10)).expect("the first failure");
        let second = rx.recv_timeout(Duration::from_secs(10)).expect("the second failure");
        assert_eq!((first.0, second.0), (TaskState::Working, TaskState::AwaitingInput));
        drop(listener);

        // Nothing listening at all fails fast, from the worker too.
        let _ = std::fs::remove_file(&path);
        let (tx, rx) = mpsc::channel();
        r.report_later(state(TaskState::Working, None), move |e| {
            let _ = tx.send(e.to_string());
        });
        assert!(rx.recv_timeout(Duration::from_secs(10)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon on `path` that accepts one report with `daemon` features,
    /// refuses a token count when `refuse_count`, and hands back the names of
    /// the messages it was sent, in order.
    fn one_report_daemon(
        path: &Path,
        daemon: Features,
        refuse_count: bool,
    ) -> std::thread::JoinHandle<Vec<&'static str>> {
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind");
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let codec = PostcardCodec;
            let hello: ClientMsg = recv(&mut sock, &codec).expect("hello");
            let n = artm_proto::handshake::accept(&hello, daemon, true, false).expect("accept");
            let ok = artm_proto::handshake::hello_ok(
                &n,
                "test",
                artm_core::ClientId::from_raw(1).expect("a non-zero id"),
            );
            send(&mut sock, &codec, &ok).expect("hello ok");
            let mut seen = Vec::new();
            while let Ok(msg) = recv::<ClientMsg>(&mut sock, &codec) {
                let answer = match msg {
                    ClientMsg::ReportAgentTokens { .. } => {
                        seen.push("tokens");
                        if refuse_count {
                            DaemonMsg::Error {
                                code: artm_proto::ErrorCode::NotFound,
                                text: "no run yet".to_owned(),
                            }
                        } else {
                            DaemonMsg::AgentTokens(Vec::new())
                        }
                    }
                    ClientMsg::ReportAgentState { .. } => {
                        seen.push("state");
                        DaemonMsg::AgentList(Vec::new())
                    }
                    _ => {
                        seen.push("other");
                        break;
                    }
                };
                send(&mut sock, &codec, &answer).expect("answer");
            }
            seen
        })
    }

    /// The count goes ahead of the state, on the same connection, so it is
    /// recorded before the state change a client re-asks on; a daemon that
    /// never heard of counts is sent only the state; and a count refused --
    /// the first report from a pane, before its run exists -- does not stop
    /// the state that follows it.
    #[test]
    fn the_token_count_rides_ahead_of_the_state_and_only_where_understood() {
        let dir = std::env::temp_dir().join(format!(
            "artm-agent-tokens-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let count = TokenCount { input: 96_000, cached: 80_000, output: 7_200 };
        for (daemon, refuse, expect) in [
            (Features::AGENT_STATE | Features::AGENT_TOKENS, false, vec!["tokens", "state"]),
            (Features::AGENT_STATE, false, vec!["state"]),
            (Features::AGENT_STATE | Features::AGENT_TOKENS, true, vec!["tokens", "state"]),
        ] {
            let path = dir.join("d.sock");
            let _ = std::fs::remove_file(&path);
            let server = one_report_daemon(&path, daemon, refuse);
            let r = Reporter::new(Some("1.1".to_owned()), path.clone());
            r.set_tokens(count);
            assert!(r.report(&state(TaskState::Working, None)).expect("delivered"));
            drop(r);
            assert_eq!(server.join().expect("the daemon thread"), expect, "{daemon:?}");
        }
        // Nothing counted yet: no count is sent at all.
        let path = dir.join("d.sock");
        let _ = std::fs::remove_file(&path);
        let server =
            one_report_daemon(&path, Features::AGENT_STATE | Features::AGENT_TOKENS, false);
        let r = Reporter::new(Some("1.1".to_owned()), path);
        assert!(r.report(&state(TaskState::Working, None)).expect("delivered"));
        drop(r);
        assert_eq!(server.join().expect("the daemon thread"), vec!["state"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The connect itself is bounded: a listener whose queue is full is given
    /// up on after the timeout rather than waited for.
    #[test]
    fn a_full_listen_queue_times_the_connect_out() {
        let dir = std::env::temp_dir().join(format!(
            "artm-agent-backlog-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("full.sock");
        let _ = std::fs::remove_file(&path);
        // A listener with the shortest queue there is, so it fills in a few
        // connections rather than the system's four thousand.
        let listener = rustix::net::socket(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            None,
        )
        .expect("socket");
        let addr = rustix::net::SocketAddrUnix::new(&path).expect("address");
        rustix::net::bind(&listener, &addr).expect("bind");
        rustix::net::listen(&listener, 0).expect("listen");
        // Fill the queue: connections nobody accepts, until one is refused.
        let mut held = Vec::new();
        let mut full = false;
        for _ in 0..64 {
            match connect(&path, Duration::from_millis(50)) {
                Ok(s) => held.push(s),
                Err(_) => {
                    full = true;
                    break;
                }
            }
        }
        assert!(full, "the queue never filled");
        let began = Instant::now();
        assert!(connect(&path, Duration::from_millis(100)).is_err());
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_socket_is_the_one_the_daemon_listens_on() {
        let r = Reporter::from_env(Path::new("/run/user/1000"), "default");
        assert!(r.socket.ends_with("default.sock"), "{:?} must be the daemon's own path", r.socket);
        assert!(r.socket.starts_with("/run/user/1000/artm"), "{:?}", r.socket);
    }
}
