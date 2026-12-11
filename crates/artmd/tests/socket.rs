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
//! - **A run.** A real run forks bash inside bubblewrap and calls Anthropic.
//!   The daemon is started with runs refused, so `artm run` is tested as "the
//!   request is understood and the refusal is honest" and no further.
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
            // Runs refused: see the module doc.
            let launcher = Box::new(artmd::runs::RefusingLauncher);
            let daemon = artmd::Daemon::new(
                loaded,
                Box::new(artm_pty::LinuxPtySupervisor::new()),
                launcher,
                artmd::serve::now_ms(),
            );
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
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
            if let Err(e) = artmd::serve::block_on_serve(daemon, lock, cfg, rx) {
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
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut primed = false;
    let mut saw_marker = false;
    let marker = "artm-e2e-marker";

    // `echo` rather than a prompt: a prompt depends on the test machine's
    // shell configuration, and a string this test chose does not.
    client
        .request(&ClientMsg::Input {
            pane: snapshot_pane,
            bytes: format!("echo {marker}\n").into_bytes(),
        })
        .expect("input");

    while Instant::now() < deadline && !saw_marker {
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
        if primed && let Some(m) = mirror.get(snapshot_pane) {
            saw_marker = (0..i64::from(m.grid().size().rows))
                .filter_map(|r| m.grid().line_text(r))
                .any(|line| line.contains(marker));
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert!(primed, "the daemon never sent an authoritative snapshot");
    assert!(
        saw_marker,
        "what the shell printed never reached the client's mirror; it holds:\n{}",
        mirror
            .get(snapshot_pane)
            .map(|m| (0..i64::from(m.grid().size().rows))
                .filter_map(|r| m.grid().line_text(r))
                .collect::<Vec<_>>()
                .join("\n"))
            .unwrap_or_default()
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

/// Runs are refused by this daemon, and the point of the test is that the
/// refusal is a *protocol* answer: understood, attributed, and readable.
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
        .expect_err("this daemon was started with runs refused");
    assert!(err.to_string().contains("runs disabled"), "{err}");

    // And the run still exists, failed, because that is a fact about the run.
    match client.exchange(&ClientMsg::ListSessions).expect("list") {
        DaemonMsg::SessionList(list) => {
            let states = &list.iter().find(|s| s.name == "runs").expect("the session").run_states;
            assert_eq!(
                states,
                &vec![(artm_core::TaskState::Failed, 1)],
                "a run that could not start is a failed run, not a missing one"
            );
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
        lines.iter().any(|l| l == "session watched created"),
        "the stream never reported the session: {lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("the daemon stopped"),
        "a closed socket must be the last word rather than a protocol error: {lines:?}"
    );
}
