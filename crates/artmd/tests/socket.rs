//! The real client, the real daemon, a real unix socket.
//!
//! Every other test in this workspace substitutes something at this seam. The
//! client's own suite talks to `transport::loopback`, an in-process peer; the
//! daemon's own suite calls [`Daemon::handle`] directly and never opens a
//! socket. Both are the right shape for what they test, and both leave the same
//! question unanswered: *has either half ever spoken to another process?*
//!
//! This file is the answer. It starts `artmd`'s actual serve loop on a thread
//! with its own current-thread runtime, points `artm`'s actual client at the
//! socket, and asserts on what comes back. Nothing in it is a mock.
//!
//! Two things are deliberately not here, because they cannot be:
//!
//! - **A real agent.** An agent is a process that makes a worktree, forks a
//!   sandbox and calls Anthropic. What this file drives instead is the part
//!   that is artm's: a harness *reporting* its state over the socket, which is
//!   the whole of the daemon's side of the relationship.
//! - **A terminal.** `artm attach` claims the tty, which a test must never do;
//!   this drives the protocol the attach loop speaks rather than the loop.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use artm::transport::Connection;
use artm::{CLIENT_VERSION, Client};
use artm_core::Size;
use artm_proto::{AnyCodec, ClientCaps, ClientMsg, DaemonMsg, Features, Subscription, TopicSet};

/// A daemon running on its own thread, and the paths it was given.
struct Harness {
    runtime: PathBuf,
    state: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn start() -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("artmd-e2e-{}-{n}", std::process::id()));
        let runtime = root.join("run");
        let state = root.join("state");
        std::fs::create_dir_all(&runtime).expect("runtime dir");
        std::fs::create_dir_all(&state).expect("state dir");

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let runtime_for_thread = runtime.clone();
        let state_for_thread = state.clone();
        let thread = std::thread::spawn(move || {
            let loaded = artm_config::Loader::new(artm_config::Paths::rooted(
                std::path::Path::new("/nonexistent-artmd-e2e-config"),
            ))
            .load()
            .expect("the defaults must load");
            let lock = artmd::SingleInstance::acquire(&runtime_for_thread, "e2e")
                .expect("the lock is free");
            // No provider is reachable from a test: see the module doc.
            let daemon = artmd::Daemon::new(
                loaded,
                Box::new(artm_pty::LinuxPtySupervisor::new()),
                Box::new(artmd::RefusingProber),
                artmd::serve::now_ms(),
            );
            // Nothing in this harness defers a reply — the prober refuses
            // before it reaches a network — but the channel is what the daemon
            // reads, so it exists.
            let (_deferred_tx, deferred_rx) = tokio::sync::mpsc::unbounded_channel();
            // Nor does it remove a worktree: the daemon keeps its default
            // `RefusingRemover`, so this channel exists only because `serve`
            // reads it.
            let (_removed_tx, removed_rx) = tokio::sync::mpsc::unbounded_channel();
            // Nor does it sample one: the default `NoSampler` stays, so every
            // worktree's changes are unknown and this channel exists only
            // because `serve` reads it.
            let (_sample_tx, sample_rx) = tokio::sync::mpsc::unbounded_channel();
            let cfg = artmd::serve::ServeConfig {
                runtime_dir: runtime_for_thread.clone(),
                state_dir: state_for_thread,
                session_name: "e2e".to_owned(),
                loader: artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
                    "/nonexistent-artmd-e2e-config",
                ))),
            };
            // The socket exists from here on: `serve` binds before it awaits.
            drop(ready_tx);
            if let Err(e) =
                artmd::serve::block_on_serve(daemon, lock, cfg, deferred_rx, removed_rx, sample_rx)
            {
                // Not `eprintln!`: the lints forbid it, and a test that fails
                // because its daemon stopped fails on its own assertion
                // anyway. This is for the person reading the log.
                tracing::error!(error = %e, "the test daemon stopped");
            }
        });

        // `ready_tx` is dropped once the thread has built everything up to the
        // bind, so a disconnect here means the daemon is at or past it.
        let _ = ready_rx.recv();
        let harness = Self { runtime, state, thread: Some(thread) };
        harness.wait_for_socket();
        harness
    }

    fn socket(&self) -> PathBuf {
        artm_proto::socket_path(&self.runtime, "e2e")
    }

    fn wait_for_socket(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.socket().exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the daemon never bound {}", self.socket().display());
    }

    /// A connected, handshaken client.
    fn client(&self) -> Client<std::os::unix::net::UnixStream> {
        let stream = artm::transport::connect(&self.runtime, "e2e").expect("connect");
        // A read timeout, so a daemon that says nothing is a failed test rather
        // than a hung one.
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("read timeout");
        let mut client = Client::new(stream, AnyCodec::default());
        let negotiated = client.handshake(Features::client_default()).expect("handshake");
        assert_eq!(negotiated.codec, artm_proto::Codec::Postcard);
        client
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // `kill-server` through the protocol, which is also the only way a user
        // stops a daemon.
        if self.socket().exists()
            && let Ok(stream) = artm::transport::connect(&self.runtime, "e2e")
        {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut client = Client::new(stream, AnyCodec::default());
            if client.handshake(Features::client_default()).is_ok() {
                let _ = client.exchange(&ClientMsg::KillServer);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(self.runtime.parent().unwrap_or(&self.runtime));
    }
}

/// Type into a pane and wait until some line of its mirror contains `needle`.
///
/// Extracted because the waiting is the part that is easy to get subtly wrong,
/// and two tests now need it: a mirror that has had no snapshot yet holds
/// nothing at all, and a delta computed for another layout epoch must be
/// detected rather than applied. Both of those are asserted here, so a test
/// using this helper is asserting them too.
///
/// Returns whether the needle turned up before the deadline; the caller owns
/// the failure message, because only the caller knows what it was looking for.
fn type_and_wait(
    client: &mut Client<std::os::unix::net::UnixStream>,
    mirror: &mut artm::Mirror,
    pane: artm_core::PaneId,
    epoch: u64,
    input: &str,
    needle: &str,
) -> bool {
    client.request(&ClientMsg::Input { pane, bytes: input.as_bytes().to_vec() }).expect("input");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut primed = false;
    while Instant::now() < deadline {
        for msg in client.pump().expect("pump") {
            match msg {
                DaemonMsg::Snapshot { pane, grid } => {
                    mirror.apply_snapshot(pane, &grid).expect("a snapshot applies");
                    primed = true;
                }
                DaemonMsg::FrameDelta { epoch: got, panes, focus } => {
                    assert_eq!(got, epoch, "a delta from another epoch would be discarded");
                    let verdicts = mirror.apply_frame(got, &panes, focus).expect("apply");
                    for (pane, verdict) in verdicts {
                        assert_eq!(
                            verdict,
                            artm::Applied::Ok,
                            "pane {pane} refused a delta the daemon computed for it"
                        );
                    }
                }
                _ => {}
            }
        }
        if primed && mirror_lines(mirror, pane).iter().any(|line| line.contains(needle)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(primed, "the daemon never sent an authoritative snapshot");
    false
}

/// Every line a pane's mirror holds, for a failure message that shows the
/// screen instead of asserting about one.
fn mirror_lines(mirror: &artm::Mirror, pane: artm_core::PaneId) -> Vec<String> {
    mirror
        .get(pane)
        .map(|m| {
            (0..i64::from(m.grid().size().rows))
                .filter_map(|r| m.grid().line_text(r))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn caps() -> ClientCaps {
    ClientCaps {
        size: Size::new(100, 30),
        truecolor: true,
        sync_output: true,
        kitty_kbd: false,
        mouse: true,
    }
}

/// The first thing that has ever gone end to end: a handshake over a socket.
#[test]
fn the_client_and_the_daemon_complete_a_handshake_over_a_real_socket() {
    let h = Harness::start();
    let stream = artm::transport::connect(&h.runtime, "e2e").expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    let mut conn = Connection::new(stream, AnyCodec::default());
    conn.send_request(&artm_proto::handshake::hello(
        artm_proto::Codec::Postcard,
        Features::client_default(),
        CLIENT_VERSION,
    ))
    .expect("send");
    match conn.recv_reply().expect("a reply") {
        DaemonMsg::HelloOk { proto_major, features, daemon_version, .. } => {
            assert_eq!(proto_major, artm_proto::PROTO_MAJOR);
            assert_eq!(daemon_version, artmd::DAEMON_VERSION);
            assert_eq!(
                features,
                Features::client_default() & Features::daemon_default(),
                "the negotiated set is the intersection and nothing else"
            );
        }
        other => panic!("expected HelloOk, got {other:?}"),
    }
}

#[test]
fn a_ping_goes_out_and_a_pong_comes_back() {
    let h = Harness::start();
    let mut client = h.client();
    assert_eq!(
        client.exchange(&ClientMsg::Ping { token: 4242 }).expect("pong"),
        DaemonMsg::Pong { token: 4242 }
    );
}

/// `artm ls` against a daemon that has nothing, then against one that has a
/// session with a real shell in it.
#[test]
fn a_session_created_over_the_socket_appears_in_the_listing_with_a_live_pane() {
    let h = Harness::start();
    let mut client = h.client();
    match client.exchange(&ClientMsg::ListSessions).expect("list") {
        DaemonMsg::SessionList(list) => assert!(list.is_empty(), "{list:?}"),
        other => panic!("{other:?}"),
    }

    let created = client
        .exchange(&ClientMsg::CreateSession {
            name: Some("work".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create");
    let session = match created {
        DaemonMsg::Attached { session, .. } => session,
        other => panic!("{other:?}"),
    };
    assert_eq!(session.summary.name, "work");
    assert_eq!(session.panes.len(), 1);
    assert_eq!(session.panes[0].size, Size::new(100, 30));

    match client.exchange(&ClientMsg::ListSessions).expect("list") {
        DaemonMsg::SessionList(list) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].name, "work");
            assert_eq!(list[0].panes, 1);
        }
        other => panic!("{other:?}"),
    }
}

/// The whole of this change, over a real socket: a process in a pane says what
/// it is doing, a second client learns of it from the event stream, and the
/// agent is in the inventory under the session it belongs to.
///
/// Two connections on purpose. A harness reports from inside its own pane and
/// is attached to nothing; the multiplexer is attached and subscribed. They are
/// different clients with different jobs, and the only thing joining them is
/// the daemon.
#[test]
fn a_harness_reports_its_state_and_an_attached_client_hears_about_it() {
    let h = Harness::start();
    let mut watcher = h.client();

    let created = watcher
        .exchange(&ClientMsg::CreateSession {
            name: Some("work".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(80, 24),
            branch: None,
            from_ref: None,
        })
        .expect("create");
    let (session, pane) = match created {
        DaemonMsg::Attached { session, .. } => (session.summary.id, session.panes[0].id),
        other => panic!("{other:?}"),
    };
    watcher
        .request(&ClientMsg::Subscribe(artm_proto::Subscription {
            topics: artm_proto::TopicSet::monitoring(),
            since_seq: None,
            filter: artm_proto::EventFilter::default(),
            coalesce_ms: 0,
        }))
        .expect("subscribe");

    // The reporter: a second connection, as `artm agent waiting` is.
    let mut harness = h.client();
    let token = artm_proto::agent_token(session, pane);
    let answer = harness
        .exchange(&ClientMsg::ReportAgentState {
            token,
            report: artm_proto::AgentReport {
                state: artm_core::TaskState::AwaitingInput,
                confidence: artm_core::Confidence::Certain,
                note: Some("may I apply the patch?".into()),
                label: Some("review".into()),
            },
        })
        .expect("the report must be answered");
    let run = match answer {
        DaemonMsg::AgentList(agents) => {
            assert_eq!(agents.len(), 1, "{agents:?}");
            assert_eq!(agents[0].session, session, "the agent knows its project");
            assert_eq!(agents[0].state, artm_core::TaskState::AwaitingInput);
            assert_eq!(
                agents[0].harness, None,
                "a pane artm did not spawn as a harness has no name to print"
            );
            agents[0].run
        }
        other => panic!("a report must come back as the agent it recorded: {other:?}"),
    };

    // And the watcher hears it, which is the point: a backgrounded agent that
    // needs a person has to reach whoever is looking at the multiplexer.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut heard = None;
    while std::time::Instant::now() < deadline && heard.is_none() {
        for msg in watcher.pump().expect("pump") {
            if let DaemonMsg::Events(evs) = msg {
                for ev in evs {
                    if let artm_proto::Payload::Run(artm_proto::RunEvent::StateChanged {
                        run: r,
                        to,
                        reason,
                        urgency,
                        ..
                    }) = ev.payload
                    {
                        heard = Some((r, to, reason, urgency));
                    }
                }
            }
        }
    }
    let (r, to, reason, urgency) = heard.expect("the transition must reach a subscriber");
    assert_eq!(r, run);
    assert_eq!(to, artm_core::TaskState::AwaitingInput);
    assert!(
        matches!(&reason, artm_proto::Reason::HarnessReported { detail: Some(d) } if d.contains("patch")),
        "the reason must say it was reported, and carry the note: {reason:?}"
    );
    assert_eq!(urgency, artm_core::Urgency::High, "an agent waiting on a person is urgent");

    // The inventory spans sessions and is what a tree of projects is drawn
    // from, so the attached client can ask for it too.
    match watcher.exchange(&ClientMsg::ListAgents).expect("list the agents") {
        DaemonMsg::AgentList(agents) => {
            assert_eq!(agents.len(), 1, "{agents:?}");
            assert_eq!(agents[0].label.as_deref(), Some("review"));
        }
        other => panic!("{other:?}"),
    }
}

/// The folder a session's shell is in, which is what the client labels a space
/// by: a session may be named anything, and the directory is the name a person
/// recognises the project by.
#[test]
fn the_daemon_reports_the_folder_each_sessions_shell_is_in() {
    let h = Harness::start();
    let mut client = h.client();
    match client.exchange(&ClientMsg::ListSessionPaths).expect("list the paths") {
        DaemonMsg::SessionPaths(paths) => assert!(paths.is_empty(), "{paths:?}"),
        other => panic!("{other:?}"),
    }

    let created = client
        .exchange(&ClientMsg::CreateSession {
            name: Some("topic-branch".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create");
    let session = match created {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };

    match client.exchange(&ClientMsg::ListSessionPaths).expect("list the paths") {
        DaemonMsg::SessionPaths(paths) => {
            assert_eq!(paths.len(), 1, "{paths:?}");
            assert_eq!(paths[0].session, session);
            assert_eq!(paths[0].cwd, "/tmp");
        }
        other => panic!("{other:?}"),
    }
}

/// The path the whole protocol exists for: a shell writes to a pty inside the
/// daemon, and the bytes arrive at a client as a delta it can apply.
#[test]
fn what_the_shell_prints_reaches_the_client_as_a_delta_it_can_apply() {
    let h = Harness::start();
    let mut client = h.client();
    let session = match client
        .exchange(&ClientMsg::CreateSession {
            name: Some("live".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create")
    {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };

    let attached = client.attach(Some(session), caps(), false).expect("attach");
    // The client's own mirror, told what it is attached to by the daemon's own
    // `Attached` — which is where the epoch comes from. A mirror that only
    // learned its panes would refuse every delta as `StaleEpoch`, because the
    // epoch is what makes a delta for the old layout detectable.
    let mut mirror = artm::Mirror::new();
    let (snapshot_pane, epoch) = match attached {
        DaemonMsg::Attached { session, epoch } => {
            mirror.attached(&session, epoch);
            (session.focus, epoch)
        }
        other => panic!("{other:?}"),
    };
    let marker = "artm-e2e-marker";
    // `echo` rather than a prompt: a prompt depends on the test machine's
    // shell configuration, and a string this test chose does not.
    let saw_marker = type_and_wait(
        &mut client,
        &mut mirror,
        snapshot_pane,
        epoch,
        &format!("echo {marker}\n"),
        marker,
    );
    assert!(
        saw_marker,
        "what the shell printed never reached the client's mirror; it holds:\n{}",
        mirror_lines(&mirror, snapshot_pane).join("\n")
    );
}

/// Two clients on one session, one of which does not read its socket until the
/// end, over the real transport.
///
/// The fast client must see nothing of its neighbour's trouble, and the slow
/// one must be able to apply every frame it eventually reads, in order, without
/// a single refusal. That is the whole claim of commit-on-send made against a
/// real socket: a client that falls behind is coalesced, so what it finally
/// reads is a chain of deltas each of which bases on the one before it, rather
/// than a hole and a full grid.
///
/// If this regresses, the symptom in the field is a second attached terminal
/// that freezes and resyncs while the first one is fine.
#[test]
fn a_client_that_reads_nothing_costs_the_other_client_nothing_and_still_applies_in_order() {
    let h = Harness::start();
    let mut fast = h.client();
    let session = match fast
        .exchange(&ClientMsg::CreateSession {
            name: Some("shared".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create")
    {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };

    let mut mirrors = Vec::new();
    let mut slow = h.client();
    for client in [&mut fast, &mut slow] {
        let attached = client.attach(Some(session), caps(), false).expect("attach");
        let mut mirror = artm::Mirror::new();
        match attached {
            DaemonMsg::Attached { session, epoch } => {
                mirror.attached(&session, epoch);
                mirrors.push((mirror, session.focus, epoch));
            }
            other => panic!("{other:?}"),
        }
    }
    let (mut slow_mirror, slow_pane, slow_epoch) = mirrors.pop().expect("the slow client's mirror");
    let (mut fast_mirror, fast_pane, fast_epoch) = mirrors.pop().expect("the fast client's mirror");

    // The fast client drives the shell and keeps up. The slow one has not
    // pumped a single byte off its socket since it attached.
    let marker = "artm-two-clients";
    let saw = type_and_wait(
        &mut fast,
        &mut fast_mirror,
        fast_pane,
        fast_epoch,
        &format!("echo {marker}\n"),
        marker,
    );
    assert!(
        saw,
        "the fast client saw nothing of its own shell; it holds:\n{}",
        mirror_lines(&fast_mirror, fast_pane).join("\n")
    );

    // Now the slow client reads its backlog. Every delta in it must apply:
    // each one is a delta from the frame before it, which is the property a
    // drop-and-resync daemon could not offer.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut primed = false;
    while Instant::now() < deadline {
        for msg in slow.pump().expect("pump") {
            match msg {
                DaemonMsg::Snapshot { pane, grid } => {
                    slow_mirror.apply_snapshot(pane, &grid).expect("a snapshot applies");
                    primed = true;
                }
                DaemonMsg::FrameDelta { epoch, panes, focus } => {
                    assert_eq!(epoch, slow_epoch);
                    for (pane, verdict) in
                        slow_mirror.apply_frame(epoch, &panes, focus).expect("apply")
                    {
                        assert_eq!(
                            verdict,
                            artm::Applied::Ok,
                            "pane {pane} refused a delta: a client that fell behind was sent one \
                             against a screen it never had"
                        );
                    }
                }
                _ => {}
            }
        }
        if primed && mirror_lines(&slow_mirror, slow_pane).iter().any(|l| l.contains(marker)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "the slow client never caught up; it holds:\n{}",
        mirror_lines(&slow_mirror, slow_pane).join("\n")
    );
}

/// The daemon tells every pane which session it is in, and that is the fact the
/// client's nesting refusal is built on.
///
/// Asked of the shell rather than of the daemon's own `PtyConfig`, because the
/// claim is about what a process started in a pane can *see*: the client that
/// refuses to attach a terminal to the session that terminal is a pane of reads
/// this variable out of its own environment and compares it to the name the
/// user typed. A daemon that exported the id, or a different variable, or
/// nothing, would turn that refusal silently off — and the symptom would not be
/// an error, it would be the freeze the check exists to prevent.
#[test]
fn a_pane_is_told_the_name_of_the_session_it_belongs_to() {
    let h = Harness::start();
    let mut client = h.client();
    let session = match client
        .exchange(&ClientMsg::CreateSession {
            name: Some("nested".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create")
    {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };

    let mut mirror = artm::Mirror::new();
    let (pane, epoch) = match client.attach(Some(session), caps(), false).expect("attach") {
        DaemonMsg::Attached { session, epoch } => {
            mirror.attached(&session, epoch);
            (session.focus, epoch)
        }
        other => panic!("{other:?}"),
    };

    // The marker makes the answer distinguishable from the echoed command
    // itself, which also contains the variable's name but not its value.
    let found = type_and_wait(
        &mut client,
        &mut mirror,
        pane,
        epoch,
        &format!("echo in-${}\n", artm_proto::SESSION_ENV),
        "in-nested",
    );
    assert!(
        found,
        "a pane must be able to see which session it is in; its screen holds:\n{}",
        mirror_lines(&mirror, pane).join("\n")
    );
}

#[test]
fn an_event_subscription_delivers_what_happens_next() {
    let h = Harness::start();
    let mut client = h.client();
    client
        .subscribe(Subscription {
            topics: TopicSet::all(),
            since_seq: None,
            filter: artm_proto::EventFilter::default(),
            coalesce_ms: 0,
        })
        .expect("subscribe");
    client
        .request(&ClientMsg::CreateSession {
            name: Some("watched".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(80, 24),
            branch: None,
            from_ref: None,
        })
        .expect("create");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut created = false;
    while Instant::now() < deadline && !created {
        for msg in client.pump().expect("pump") {
            if let DaemonMsg::Events(events) = msg {
                created |= events.iter().any(|e| {
                    matches!(&e.payload, artm_proto::Payload::SessionCreated { name, .. } if name == "watched")
                });
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(created, "a subscriber was told nothing about a session being created");
}

/// No daemon starts a turn loop any more, and the point of the test is that
/// the refusal is a *protocol* answer: understood, attributed, and pointing at
/// the verb that does work.
#[test]
fn a_run_this_daemon_cannot_start_is_refused_with_a_sentence() {
    let h = Harness::start();
    let mut client = h.client();
    let session = match client
        .exchange(&ClientMsg::CreateSession {
            name: Some("runs".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(80, 24),
            branch: None,
            from_ref: None,
        })
        .expect("create")
    {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };
    let err = client
        .exchange(&ClientMsg::SpawnRun {
            session,
            pane: None,
            prompt: "fix the failing test".into(),
            label: Some("fix".into()),
        })
        .expect_err("no daemon runs a turn loop of its own");
    assert!(err.to_string().contains("artm agent spawn"), "the way in must be named: {err}");

    // And nothing was recorded, because nothing started.
    match client.exchange(&ClientMsg::ListSessions).expect("list") {
        DaemonMsg::SessionList(list) => {
            let states = &list.iter().find(|s| s.name == "runs").expect("the session").run_states;
            assert!(states.is_empty(), "a request that was refused leaves no run: {states:?}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_second_daemon_on_the_same_socket_is_refused_by_the_lock() {
    let h = Harness::start();
    let err = artmd::SingleInstance::acquire(&h.runtime, "e2e").expect_err("one daemon per socket");
    assert!(err.to_string().contains("kill-server"), "{err}");
    assert!(h.state.exists());
}

/// A client crash and a clean detach are indistinguishable from the daemon's
/// side, and the session survives both. That is the reason the daemon exists.
#[test]
fn a_client_that_disappears_does_not_take_its_session_with_it() {
    let h = Harness::start();
    let session = {
        let mut client = h.client();
        let session = match client
            .exchange(&ClientMsg::CreateSession {
                name: Some("survivor".into()),
                cwd: Some("/tmp".into()),
                size: Size::new(80, 24),
                branch: None,
                from_ref: None,
            })
            .expect("create")
        {
            DaemonMsg::Attached { session, .. } => session.summary.id,
            other => panic!("{other:?}"),
        };
        client.attach(Some(session), caps(), false).expect("attach");
        session
        // Dropped without a Detach: this is the crash.
    };

    let mut second = h.client();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match second.exchange(&ClientMsg::ListSessions).expect("list") {
            DaemonMsg::SessionList(list) => {
                let found = list.iter().find(|s| s.id == session);
                let s = found.expect("the session outlived the client that made it");
                if s.attached == 0 {
                    break;
                }
            }
            other => panic!("{other:?}"),
        }
        assert!(Instant::now() < deadline, "the daemon never noticed the client was gone");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `artm dash`, end to end: a subscription that is never answered, a stream
/// that is, and a shutdown that ends it.
///
/// This is the test v0.1.0 did not have. `dash` was routed through the
/// request-and-reply path, so it blocked on a reply to `Subscribe` that the
/// daemon is right never to send, and nothing noticed: the client's own suite
/// drove the roster from events handed to it directly, never from a socket.
/// So the assertion is about the *shape* — the watcher hears events it was
/// sent no reply for, and reports the closing socket as a shutdown rather than
/// as a protocol error.
#[test]
fn dash_streams_events_it_was_never_sent_a_reply_for() {
    let h = Harness::start();

    // The watcher runs the way a real one does: its own connection, no read
    // timeout, blocking until the daemon has something to say. It also creates
    // the session itself, which is what makes the test deterministic — the
    // daemon processes one connection's messages in order, so the subscription
    // is registered before the event it must not miss. Across two connections
    // there is no such guarantee.
    let runtime = h.runtime.clone();
    let watcher = std::thread::spawn(move || -> Vec<String> {
        let stream = artm::transport::connect(&runtime, "e2e").expect("connect");
        let mut client = Client::new(stream, AnyCodec::default());
        client.handshake(Features::client_default()).expect("handshake");
        client.subscribe(Subscription::default()).expect("subscribe");
        // Sent without waiting for the reply, which arrives on the same stream
        // and is one of the messages `stream_events` is supposed to ignore
        // rather than treat as a protocol error.
        client
            .request(&ClientMsg::CreateSession {
                name: Some("watched".into()),
                cwd: Some("/tmp".into()),
                size: Size::new(80, 24),
                branch: None,
                from_ref: None,
            })
            .expect("create");
        let (mut out, captured) = artm::Output::buffer();
        // Ends on the hangup `kill-server` causes, which is how a user's
        // `artm dash` ends too.
        artm::dash::stream_events(&mut out, &mut client, artm::Watcher::new())
            .expect("the stream must not fail");
        captured.lines()
    });

    // Stop the daemon once the session the watcher asked for exists, so the
    // stream has something in it before the socket closes.
    let mut control = h.client();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let listed = match control.exchange(&ClientMsg::ListSessions).expect("list") {
            DaemonMsg::SessionList(list) => list.iter().any(|s| s.name == "watched"),
            other => panic!("{other:?}"),
        };
        assert!(Instant::now() < deadline, "the watcher never got its session created");
        if listed {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // `Subscription::default` coalesces for 100ms, so the event exists before
    // it has been sent. Shutting down inside that window drops it — which is a
    // real property of the daemon and not what this test is about — so give the
    // batch three windows to go out.
    std::thread::sleep(Duration::from_millis(300));
    let _ = control.exchange(&ClientMsg::KillServer);

    let lines = watcher.join().expect("the watcher thread");
    assert!(
        // Every event line carries the event's own `ts_ms` as a clock time now
        // (see `artm::dash::clock_hms`), so this matches the description rather
        // than the whole line.
        lines.iter().any(|l| l.ends_with("session watched created")),
        "the stream never reported the session: {lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("the daemon stopped"),
        "a closed socket must be the last word rather than a protocol error: {lines:?}"
    );
}

/// The attach loop itself, driven against the real daemon over the real socket.
///
/// This file's module doc used to say a terminal "cannot be here", and that is
/// still true — but it conflated two things. The *tty* cannot be here: putting
/// the suite's own terminal into raw mode is the one thing these tests must
/// never do. The *loop* can, because `artm::Driver` is the seam between the two:
/// everything above it is the real client, and what sits below it here is a
/// socket pair standing in for the terminal's descriptor and a `NullBackend`
/// standing in for its screen. Nothing else is substituted. The daemon forks a
/// real bash onto a real pty, as `what_the_shell_prints_reaches_the_client`
/// already does.
///
/// What it proves, in order: an attached client attaches over a socket; the
/// daemon's authoritative state reaches its mirror and is composed; a keystroke
/// routed through the real keymap reaches the pty and the shell's own echo comes
/// back as a delta and is drawn; and `d` in normal mode detaches without taking
/// the session with it.
#[test]
fn the_attach_loop_draws_what_the_shell_echoes_and_detaches_without_killing_it() {
    let h = Harness::start();
    let mut client = h.client();
    let session = match client
        .exchange(&ClientMsg::CreateSession {
            name: Some("attached".into()),
            cwd: Some("/tmp".into()),
            size: Size::new(100, 30),
            branch: None,
            from_ref: None,
        })
        .expect("create")
    {
        DaemonMsg::Attached { session, .. } => session.summary.id,
        other => panic!("{other:?}"),
    };

    // A socket pair where the terminal would be. `Terminal` polls it and reads
    // it exactly as it polls and reads a tty, and `tcgetwinsize` on it fails,
    // which is the path that leaves the size the client was given alone.
    let (keyboard, screen_side) =
        std::os::unix::net::UnixStream::pair().expect("a stand-in for the terminal");
    let wire = rustix::io::dup(std::os::fd::AsFd::as_fd(client.connection().channel()))
        .expect("a duplicate of the socket to poll");
    let mut driver = artm::Terminal::new(screen_side.into(), wire);
    let mut backend = artm::NullBackend::new(Size::new(100, 30));

    let cfg = artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
        "/nonexistent-artmd-e2e-config",
    )))
    .load()
    .expect("the defaults must load");
    let mut attached =
        artm::Attachment::new(client, &cfg, Size::new(100, 30), artm::TermCaps::minimal());
    attached.attach(Some(session), false).expect("the attach must be accepted");
    assert!(
        attached.workbench().view_pane().is_some(),
        "attaching must bind the view to a pane the daemon named"
    );

    // `echo` and a marker this test chose, rather than a prompt: a prompt
    // depends on the machine's shell configuration.
    let marker = "artm-attach-marker";
    std::io::Write::write_all(&mut { &keyboard }, format!("echo {marker}\n").as_bytes())
        .expect("the keystrokes must reach the stand-in terminal");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut drawn = false;
    while Instant::now() < deadline && !drawn {
        assert!(
            attached.step(&mut driver, &mut backend).expect("a step must not fail").is_none(),
            "nothing has asked the loop to stop yet"
        );
        drawn = (0..30).any(|row| attached.painter().row_text(row).contains(marker));
    }
    assert!(
        drawn,
        "what the shell echoed never reached the composed screen; it reads:\n{}",
        (0..30).map(|row| attached.painter().row_text(row)).collect::<Vec<_>>().join("\n")
    );
    assert!(backend.frames > 0, "a frame must have been presented to the backend");

    // `<C-Space> <C-Space>` is the sticky mode switch -- one tap would open a
    // one-shot chord and `<C-Space> D` is `view.dashboard`, not detach -- and
    // then `<C-d> <C-d>` is `client.detach`. The user's own gesture rather than
    // a method call, which is why this test is the one that notices when the
    // gesture changes — and it noticed on 2026-12-15, when `d` stopped
    // detaching and the closing sequence became two keys.
    std::io::Write::write_all(&mut { &keyboard }, b"\x00\x00\x04\x04")
        .expect("the detach keystrokes must reach the stand-in terminal");
    let mut exit = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && exit.is_none() {
        exit = attached.step(&mut driver, &mut backend).expect("a step must not fail");
    }
    assert_eq!(exit, Some(artm::Exit::Detached), "`<C-d> <C-d>` in normal mode must detach");

    // The session outlived the client, which is the whole reason the daemon
    // exists.
    let mut after = h.client();
    match after.exchange(&ClientMsg::ListSessions).expect("list") {
        DaemonMsg::SessionList(list) => {
            assert_eq!(list.len(), 1, "detaching must not take the session with it");
            assert_eq!(list[0].name, "attached");
            assert_eq!(list[0].attached, 0, "and the daemon must know nobody is watching");
        }
        other => panic!("{other:?}"),
    }
}

/// `artm provider check` end to end: the client's request, the daemon's answer.
///
/// The daemon in this harness can reach no provider, which is the interesting
/// case rather than a limitation: a provider can be configured perfectly on a
/// machine that cannot reach it, and the whole point of the verb is that the
/// user is told that *once*, here, rather than per agent.
///
/// What it asserts is deliberately independent of the machine running it. The
/// default credential source is `$ANTHROPIC_API_KEY`, and whether that is set
/// in a CI shell is not something this test should have an opinion about — so
/// it pins the shape of the answer and the one invariant that cannot depend on
/// the environment: a daemon that reaches nothing never reports a proven probe.
#[test]
fn the_provider_check_verb_is_answered_by_the_daemon_over_the_socket() {
    let h = Harness::start();
    let mut client = h.client();

    for probe in [false, true] {
        let reply = client
            .exchange(&ClientMsg::CheckProvider { probe })
            .expect("the daemon must answer a provider check");
        let status = match reply {
            DaemonMsg::ProviderStatus(s) => s,
            other => panic!("{other:?}"),
        };
        assert_eq!(status.kind, "anthropic", "the only kind this build serves");
        assert_eq!(status.model, "claude-opus-5-5");
        assert_eq!(status.effort, "high");
        assert!(status.endpoint.starts_with("https://"), "{}", status.endpoint);
        assert!(
            status.credential_source.contains("ANTHROPIC_API_KEY"),
            "the source is named and the secret never is: {}",
            status.credential_source
        );
        assert_eq!(
            status.credential.is_some(),
            status.credential_error.is_none(),
            "exactly one of resolved-to and did-not-resolve, never both and never neither"
        );
        assert!(!status.provider_reachable, "this harness starts a daemon that reaches nothing");
        assert!(
            !status.probe.as_ref().is_some_and(|p| p.verdict.is_proven()),
            "a daemon that cannot reach a provider cannot have proven one: {:?}",
            status.probe
        );

        // And it renders: the client's own renderer, against the daemon's own
        // reply, so the one thing a user actually sees is covered end to end.
        let (mut out, captured) = artm::Output::buffer();
        artm::cli::render_provider(&mut out, &status, probe).expect("render");
        let text = captured.text();
        assert!(text.contains("model\tclaude-opus-5-5"), "{text}");
        assert!(text.contains("provider\tunreachable"), "{text}");
        assert!(!text.contains("ANTHROPIC_API_KEY="), "no value, ever: {text}");
    }
}
