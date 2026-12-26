//! The loop: the listener, the connections, the clock, the signals.
//!
//! Everything a test would want to assert about the daemon is in
//! [`crate::daemon`]; this module is what is left once that has been taken out,
//! and it is deliberately dull. It owns no decisions. It reads the clock,
//! awaits file descriptors, and moves messages between a socket and a state
//! machine.
//!
//! ## The shape, and why it is this one
//!
//! `artmd` runs **tokio's current-thread scheduler**
//! ([ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)),
//! so one thread owns all mutable state and there is no locking. That is what
//! lets [`Daemon`] be a plain `&mut self` state machine, and it is why the
//! per-connection tasks are `spawn_local`: a multi-threaded scheduler would
//! force `Send + 'static` on every task and therefore a mutex around session
//! state, to buy parallelism that per-pane work does not need.
//!
//! One task per connection, one central loop. The connection tasks own their
//! sockets and do their own framing; the loop owns the daemon. Between them is
//! [`crate::lanes`], which is where backpressure becomes visible:
//!
//! - A **frame** goes into a capacity-one render slot, and the loop tells the
//!   daemon whether that slot is free *before* it builds one. A client that is
//!   still holding a frame is coalesced into rather than queued for, so it
//!   cannot build lag and is never sent a full grid for being slow.
//! - A **state transition** goes into the reliable lane, which never drops it.
//!   Overflowing that lane is a disconnect: a client that cannot be told about
//!   a transition has a view that will be wrong indefinitely, so dropping the
//!   connection is the honest outcome and the client reconnects and resyncs.
//!
//! The alternative — awaiting the send — would stall every session in the
//! process behind one client on a stalled ssh link.
//!
//! The lanes replaced a 256-message channel, and what is left of that channel
//! is a one-slot `wake` through which the loop both nudges the task and, by
//! dropping its end, ends it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use artm_core::{ClientId, Error, Result};
use artm_proto::{AnyCodec, ClientMsg, DaemonMsg, Features, FlushState, Negotiated, handshake};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::conn::{Connection, Queued, peer_is_us};
use crate::daemon::{Adopt, Daemon, Out};
use crate::lanes::{Lanes, Push};
use crate::lock::SingleInstance;
use crate::persist;
use crate::runs::Deferred;

/// How many wake-ups may be outstanding for one connection task.
///
/// One. A wake says "there is something in your lanes", and a second one says
/// the same thing: the queue the task drains is [`Lanes`], which the loop and
/// the task share, so this channel carries no messages and needs no depth.
/// What it carries is liveness — the task ends when the loop drops its sender,
/// exactly as it did when this was the message channel.
const WAKE_SLOTS: usize = 1;

/// How long a write may wait for the socket to become writable before the
/// connection is given up on.
///
/// Per wait, not per flush: a slow link that is still taking bytes keeps its
/// connection however long a big snapshot takes. What it bounds is a client
/// that has stopped reading altogether, whose task would otherwise sit in
/// `writable()` forever — not reading its socket, not noticing that the loop
/// had dropped it, and never sending `Gone`.
const FLUSH_STALL: Duration = Duration::from_secs(30);

/// How often the state file is considered for a write.
///
/// Considered, not written: [`Saver`] writes only when the state differs from
/// what it last wrote.
const SAVE_INTERVAL: Duration = Duration::from_secs(10);

/// How many concluded runs the daemon remembers. See
/// [`Daemon::prune_concluded_runs`].
const KEEP_CONCLUDED_RUNS: usize = 200;

/// The floor under `ui.frame_interval`.
///
/// 8 ms, as `artm-config` documents: a frame interval below this is a request
/// for more frames than a terminal can show and more wake-ups than a laptop
/// battery should pay for.
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(8);

/// How long the loop sleeps when nothing is running.
///
/// The mitigation for draining ptys on the tick: with no live pane and no
/// attached client there is nothing to read and nothing to draw, so the daemon
/// is not woken sixty times a second to discover that.
const IDLE_INTERVAL: Duration = Duration::from_millis(250);

/// What a serve loop needs that the daemon does not hold.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub runtime_dir: PathBuf,
    pub state_dir: PathBuf,
    pub session_name: String,
    /// Rebuilt on `SIGHUP`. Held rather than the `Loaded` it produces, because
    /// a reload has to be able to *fail* without disturbing what is running.
    pub loader: artm_config::Loader,
}

/// Milliseconds since the Unix epoch.
///
/// The only clock in the crate. Everything below takes `now_ms` as an
/// argument, which is what makes it testable.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A connection, as the loop holds it.
struct Handle {
    /// This client's outbound lanes. Shared with the task rather than sent to
    /// it, which costs nothing on one thread and is what lets the loop ask
    /// whether a frame is still in flight before it builds another.
    lanes: Rc<RefCell<Lanes>>,
    /// Nudges the task, and ends it when this end is dropped.
    wake: mpsc::Sender<()>,
    /// Bytes the connection task still has queued for the socket. Shared
    /// rather than reported, which costs nothing on one thread and means the
    /// frame logic reads a real number instead of an estimate.
    queued: Rc<Cell<usize>>,
}

impl Handle {
    /// Whether the task has anything left to write.
    fn busy(&self) -> bool {
        !self.lanes.borrow().is_empty() || self.queued.get() > 0
    }
}

/// What a connection task tells the loop.
enum Incoming {
    /// A handshake succeeded; the loop mints the client id.
    Handshook {
        negotiated: Negotiated,
        version: String,
        handle: Handle,
        id: oneshot::Sender<ClientId>,
    },
    Request {
        client: ClientId,
        msg: ClientMsg,
    },
    /// The client went away, or its connection failed in a way that ends it.
    Gone {
        client: Option<ClientId>,
        why: String,
    },
}

/// Run the daemon until it is told to stop.
///
/// `updates` is the end of the channel a launcher writes a run's observations
/// `deferred` is the receiving end of the channel a background task writes an
/// answer to a request the daemon could not answer synchronously. It is passed
/// in rather than created here because the prober needs the sending end before
/// the daemon that will own it exists.
pub async fn serve(
    mut daemon: Daemon,
    lock: SingleInstance,
    cfg: ServeConfig,
    mut deferred: mpsc::UnboundedReceiver<Deferred>,
    mut removals: mpsc::UnboundedReceiver<crate::remove::Outcome>,
    mut samples: mpsc::UnboundedReceiver<crate::changes::Sample>,
) -> Result<()> {
    let listener = UnixListener::bind(lock.socket_path())?;
    set_socket_private(lock.socket_path())?;
    tracing::info!(socket = %lock.socket_path().display(), "artmd is listening");

    let (to_loop, mut from_tasks) = mpsc::unbounded_channel::<Incoming>();
    let mut handles: HashMap<ClientId, Handle> = HashMap::new();

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(Error::Io)?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(Error::Io)?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(Error::Io)?;

    let frame = frame_interval(&daemon);
    let mut ticker = tokio::time::interval(frame);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut saver = tokio::time::interval(SAVE_INTERVAL);
    saver.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut current_interval = frame;
    let mut state_writer = Saver::default();
    // Finished `git worktree add`s, from an adder that runs them off this
    // thread. `None` for one that answers inline, which never needs reading.
    let mut worktree_adds = daemon.take_worktree_completions();

    let started = daemon.started(now_ms());
    dispatch(&mut daemon, &mut handles, started);

    // The configured hooks, copied once. `serve` runs them on blocking threads
    // and a thread cannot borrow the daemon's configuration, so this is the one
    // copy they share. A `SIGHUP` that changes the hooks does not change these:
    // a reload swaps the daemon's configuration atomically and this list is
    // refreshed from it below, which is the same discipline `RunSettings`
    // follows — a hook that is already running was started under the
    // configuration that asked for it.
    let mut hook_specs = daemon.hook_specs();
    // `daemon.post_start` is the one point with no message behind it. It fires
    // here, once the socket is bound and before the first client is served, so
    // a hook that registers this daemon somewhere can be sure there is
    // something to register.
    run_hooks(
        vec![crate::hooks::Dispatch::new("daemon.post_start", artm_run::HookVars::default())],
        &hook_specs,
    );

    loop {
        tokio::select! {
            accepted = listener.accept(), if !daemon.is_shutting_down() => {
                match accepted {
                    Ok((stream, _)) => {
                        let authorized = peer_is_us(&stream);
                        let shutting_down = daemon.is_shutting_down();
                        let to_loop = to_loop.clone();
                        tokio::task::spawn_local(async move {
                            if let Err(e) =
                                run_connection(stream, to_loop, authorized, shutting_down).await
                            {
                                tracing::debug!(error = %e, "a connection ended");
                            }
                        });
                    }
                    Err(e) => tracing::warn!(error = %e, "accept failed"),
                }
            }

            // An answer a task finished after the request that asked for it had
            // already returned. It is addressed to one client and goes nowhere
            // else, and a client that hung up in the meantime is not an error:
            // `dispatch` drops a message for a handle it no longer has.
            // A removal's outcome, which is the daemon's to absorb before the
            // client's answer goes out. Ordered ahead of `deferred` in this
            // `select!` by nothing but luck, so the completion below does not
            // depend on which arrives first: it fills the listing from whatever
            // the table says at the moment it sends.
            Some(outcome) = removals.recv() => {
                daemon.worktree_removed(outcome);
            }

            // A finished `git status`. Nothing goes out: the client polls for
            // this, so a sample changes what the *next* answer says and never
            // pushes a message at anybody. That is deliberate — a push would
            // make the daemon's sampling clock the client's redraw clock, and
            // a worktree whose files are being written continuously would then
            // repaint every sidebar in the process.
            Some(sample) = samples.recv() => {
                daemon.worktree_sampled(sample, now_ms());
            }

            // A worktree an agent was waiting for. The spawn it was made for
            // finishes now, and so does the asking client's answer; the
            // `worktree.post_create` hook it queues runs like any other.
            Some(added) = next_add(&mut worktree_adds) => {
                let out = daemon.worktree_added(added, now_ms());
                dispatch(&mut daemon, &mut handles, out);
                run_hooks(daemon.take_hooks(), &hook_specs);
            }

            Some(reply) = deferred.recv() => {
                // A removal's reply is finished here rather than by the thread
                // that did the work. The thread knows what happened to the one
                // worktree; only the daemon knows what is left, and a listing
                // assembled on that thread would be a copy of state it does not
                // own.
                let msg = match reply.msg {
                    DaemonMsg::WorktreeList { removal, .. } => DaemonMsg::WorktreeList {
                        worktrees: daemon.worktree_listing(),
                        removal,
                    },
                    other => other,
                };
                dispatch(&mut daemon, &mut handles, vec![Out { to: reply.to, msg }]);
            }

            Some(incoming) = from_tasks.recv() => {
                let now = now_ms();
                match incoming {
                    Incoming::Handshook { negotiated, version, handle, id } => {
                        let client = daemon.admit(negotiated, version, now);
                        handles.insert(client, handle);
                        if id.send(client).is_err() {
                            // The task gave up between the handshake and here.
                            let out = daemon.forget(client, now);
                            handles.remove(&client);
                            dispatch(&mut daemon, &mut handles, out);
                        }
                    }
                    Incoming::Request { client, msg } => {
                        let out = daemon.handle(client, &msg, now);
                        dispatch(&mut daemon, &mut handles, out);
                        run_hooks(daemon.take_hooks(), &hook_specs);
                    }
                    Incoming::Gone { client, why } => {
                        if let Some(client) = client {
                            tracing::info!(?client, %why, "a client went away");
                            handles.remove(&client);
                            let out = daemon.forget(client, now);
                            dispatch(&mut daemon, &mut handles, out);
                        }
                    }
                }
            }

            _ = ticker.tick() => {
                let now = now_ms();
                for (client, handle) in &handles {
                    let in_flight = handle.lanes.borrow().render_in_flight();
                    daemon.note_outbound(*client, handle.queued.get(), in_flight);
                }
                let out = daemon.tick(now);
                dispatch(&mut daemon, &mut handles, out);

                // Retune: a daemon with nothing running sleeps, and one that
                // just got a pane wakes up at frame rate.
                let wanted = frame_interval(&daemon);
                if wanted != current_interval {
                    ticker = tokio::time::interval(wanted);
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    current_interval = wanted;
                }
                if daemon.idle_expired(now) {
                    tracing::info!("idle_shutdown elapsed with no sessions; stopping");
                    let out = daemon.begin_shutdown(now);
                    dispatch(&mut daemon, &mut handles, out);
                }
            }

            _ = saver.tick() => {
                let pruned = daemon.prune_concluded_runs(KEEP_CONCLUDED_RUNS);
                if pruned > 0 {
                    tracing::info!(pruned, "concluded runs forgotten; their directories are kept");
                }
                state_writer.save(&daemon, &cfg).await;
            }

            _ = sigterm.recv() => {
                tracing::info!("SIGTERM");
                let out = daemon.begin_shutdown(now_ms());
                dispatch(&mut daemon, &mut handles, out);
            }
            _ = sigint.recv() => {
                tracing::info!("SIGINT");
                let out = daemon.begin_shutdown(now_ms());
                dispatch(&mut daemon, &mut handles, out);
            }
            _ = sighup.recv() => {
                tracing::info!("SIGHUP: reloading configuration");
                let out = match cfg.loader.load() {
                    // Whole-value replacement is the atomicity: `load` either
                    // returns a complete configuration or an error, so a broken
                    // edit cannot half-apply to a live session.
                    Ok(loaded) => daemon.reload(loaded, now_ms()),
                    Err(e) => {
                        tracing::error!(error = %e, "the configuration was not reloaded");
                        daemon.reload_failed(&e.to_string(), now_ms())
                    }
                };
                dispatch(&mut daemon, &mut handles, out);
                // A reload that changed the hooks changes what the *next* point
                // runs, never what is running: a hook already on a blocking
                // thread was started under the configuration that asked for it.
                hook_specs = daemon.hook_specs();
            }
        }

        if daemon.is_shutting_down() {
            // One last pass, so a `DaemonStopping` event and the reply to
            // `artm kill-server` reach the clients that are owed them before
            // the sockets close.
            let out = daemon.tick(now_ms());
            dispatch(&mut daemon, &mut handles, out);
            // And then wait for the connection tasks to actually write them.
            // Without this the runtime shuts down with the reply still in a
            // channel, and `artm kill-server` reports that the daemon closed
            // the connection before replying — which it did.
            drain_outbound(&handles).await;
            break;
        }
    }

    state_writer.save_now(&daemon, &cfg).await;
    daemon.stop_children();
    // The connection tasks hold the only other references to the sockets, and
    // they end when their channels close, which is now.
    drop(handles);
    tracing::info!("artmd is stopping");
    Ok(())
}

/// The next finished worktree add, or never, for an adder with no channel.
async fn next_add(
    rx: &mut Option<mpsc::UnboundedReceiver<crate::addwt::Added>>,
) -> Option<crate::addwt::Added> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// How long the loop waits for the connection tasks to flush what it queued.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Let every connection task write what is queued for it, within reason.
///
/// Yielding rather than sleeping: the tasks are on this thread, so what they
/// need is a turn, not a delay. The deadline is for the one case yielding
/// cannot fix — a client that has stopped reading its socket — where the right
/// answer is to stop anyway rather than to wait for it.
async fn drain_outbound(handles: &HashMap<ClientId, Handle>) {
    let deadline = tokio::time::Instant::now() + DRAIN_GRACE;
    while tokio::time::Instant::now() < deadline {
        if !handles.values().any(Handle::busy) {
            return;
        }
        tokio::task::yield_now().await;
    }
    tracing::debug!("a client did not take its last message before shutdown");
}

fn frame_interval(daemon: &Daemon) -> Duration {
    if !daemon.wants_frames() {
        return IDLE_INTERVAL;
    }
    Duration::from_millis(daemon.cfg.config.ui.frame_interval.as_millis()).max(MIN_FRAME_INTERVAL)
}

/// The state file's writer.
///
/// Two things it does that a plain `persist::save` on the tick did not:
///
/// - **Nothing changed, nothing written.** The snapshot is compared with the
///   last one known to be on disk (with `saved_ms` zeroed, since that changes
///   on every call), and an idle daemon stops rewriting and `fsync`ing an
///   identical file every ten seconds. Comparing the snapshot rather than
///   keeping a dirty flag is deliberate: a flag is one forgotten `mark_dirty`
///   away from a change that is never saved, and the comparison cannot miss.
/// - **Off the loop thread.** The write — now with two `fsync`s — runs on a
///   blocking thread. At most one is in flight, so two writes can never race
///   their renames and leave the older state on disk; a save asked for while
///   one is running is skipped, and the next tick catches up because the state
///   still differs from what was written.
#[derive(Default)]
struct Saver {
    /// What is known to be on disk, `saved_ms` zeroed.
    written: Option<persist::State>,
    /// The write in flight and the snapshot it is writing.
    inflight: Option<(persist::State, tokio::task::JoinHandle<Result<()>>)>,
}

impl Saver {
    /// Collect a finished write, recording what it put on disk.
    async fn settle(&mut self) {
        let Some((snap, handle)) = self.inflight.take() else { return };
        match handle.await {
            Ok(Ok(())) => self.written = Some(snap),
            Ok(Err(e)) => tracing::warn!(error = %e, "daemon state was not written"),
            Err(e) => tracing::warn!(error = %e, "the daemon state writer failed"),
        }
    }

    /// The snapshot to write, or `None` if it is what is already on disk.
    fn changed(&self, daemon: &Daemon) -> Option<persist::State> {
        let snap = daemon.state_snapshot(0);
        (self.written.as_ref() != Some(&snap)).then_some(snap)
    }

    /// Start a write if the state changed and no write is in flight.
    async fn save(&mut self, daemon: &Daemon, cfg: &ServeConfig) {
        if self.inflight.as_ref().is_some_and(|(_, h)| !h.is_finished()) {
            return;
        }
        self.settle().await;
        let Some(snap) = self.changed(daemon) else { return };
        let mut stamped = snap.clone();
        stamped.saved_ms = now_ms();
        let (dir, session) = (cfg.state_dir.clone(), cfg.session_name.clone());
        let handle = tokio::task::spawn_blocking(move || persist::save(&dir, &session, &stamped));
        self.inflight = Some((snap, handle));
    }

    /// The last save, on the way out: waited for, because nothing comes after
    /// it to catch up.
    async fn save_now(&mut self, daemon: &Daemon, cfg: &ServeConfig) {
        self.settle().await;
        self.save(daemon, cfg).await;
        self.settle().await;
    }
}

/// 0600 on the socket itself, on top of the 0700 directory.
fn set_socket_private(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Hand each message to the task that owns its client's socket.
///
/// Run each dispatched hook point on a blocking thread.
///
/// Spawned and not awaited, deliberately. A hook is the user's own program with
/// its own timeout, and the loop that called this serves every other client:
/// awaiting one here would be the thirty-second stall [`crate::hooks`] exists
/// to avoid. What comes back is a journal, and it goes to the log, because
/// nothing in the protocol describes a hook yet and inventing a message for one
/// before anybody has run one would be guessing at the shape.
///
/// `allow_exec` is `true` for the reason given in [`crate::hooks::run`]: a
/// `[[hook]]` that survived configuration layering is one the user permitted.
/// Run each queued notification on a blocking thread.
///
/// Spawned and not awaited, for exactly [`run_hooks`]'s reason: `notify-send`
/// on a machine with no notification daemon blocks until its D-Bus call times
/// out, and the loop that queued it serves every other client.
fn run_notifications(jobs: Vec<crate::notify::Job>) {
    for job in jobs {
        tokio::task::spawn_blocking(move || crate::notify::run(&job));
    }
}

fn run_hooks(dispatches: Vec<crate::hooks::Dispatch>, specs: &[artm_config::schema::HookSpec]) {
    for dispatch in dispatches {
        let specs = specs.to_vec();
        tokio::task::spawn_blocking(move || {
            for record in crate::hooks::run(&dispatch, &specs, true) {
                tracing::info!(
                    point = dispatch.point,
                    argv = ?record.argv,
                    outcome = ?record.outcome,
                    "hook"
                );
            }
        });
    }
}

/// Hand each message to its client's lanes, and tell the daemon what was
/// accepted.
///
/// This is the only place that can see both what a message is and whether it
/// fits, and it is also where **commit-on-send** happens: a client's baseline
/// advances here, after its frame is in a lane, and not where the frame was
/// computed. The order matters and is the order of `out` — a snapshot that
/// follows a delta replaces the baseline that delta advanced, which is what the
/// client's mirror does with them.
fn dispatch(daemon: &mut Daemon, handles: &mut HashMap<ClientId, Handle>, out: Vec<Out>) {
    // **Here rather than beside `run_hooks`, because every path reaches here.**
    // `run_hooks` is called after `Incoming::Request` only, which is right for
    // hooks -- every point they attach to is a thing a client asked for. A run
    // reaching `AwaitingInput` is not: it comes from pty output or a harness
    // report, neither of which is a request, and a notification queued on those
    // paths would have sat in the queue until the user happened to press a key.
    run_notifications(daemon.take_notifications());
    let mut gone = Vec::new();
    for o in out {
        let Some(handle) = handles.get(&o.to) else { continue };
        // Taken before the message moves into the lane, so nothing is cloned
        // to find out what sending it would mean.
        let adopt = Adopt::of(&o.msg);
        match handle.lanes.borrow_mut().push(o.msg) {
            Push::Queued => {
                daemon.committed(o.to, &adopt);
                // A full wake channel already says what this wake would.
                let _ = handle.wake.try_send(());
            }
            Push::RenderBusy => daemon.frame_refused(o.to, adopt.panes()),
            Push::Dropped => tracing::debug!(
                to = ?o.to,
                "a droppable event was lost for a client that is behind"
            ),
            Push::Overflow => {
                tracing::warn!(
                    to = ?o.to,
                    "this client is further behind than the daemon will buffer for it; \
                     disconnecting it, and it resyncs when it reconnects"
                );
                gone.push(o.to);
            }
        }
    }
    for client in gone {
        handles.remove(&client);
        let out = daemon.forget(client, now_ms());
        // One level of recursion at most: `forget` produces events, not
        // frames, and an event for a client that has just been removed finds
        // no handle.
        dispatch(daemon, handles, out);
    }
}

/// A `std::io::Write` over a non-blocking socket.
///
/// `FrameWriter::flush_to` already handles short writes and `WouldBlock`
/// without losing its place, so the smallest useful adapter is the one that
/// lets it keep doing that.
struct TryWrite<'a>(&'a UnixStream);

impl std::io::Write for TryWrite<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.try_write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One connection, from accept to hang-up.
async fn run_connection(
    stream: UnixStream,
    to_loop: mpsc::UnboundedSender<Incoming>,
    authorized: bool,
    shutting_down: bool,
) -> Result<()> {
    let mut conn = Connection::new(AnyCodec::default());
    let mut buf = vec![0u8; 64 * 1024];

    // The handshake first, and nothing else until it is done: a connection
    // that has not said `Hello` has no client id, so there is nothing for the
    // daemon to address a reply to.
    let hello = loop {
        stream.readable().await.map_err(Error::Io)?;
        match stream.try_read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => conn.feed(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(Error::Io(e)),
        }
        if let Some(msg) = conn.next_request()? {
            break msg;
        }
    };

    let negotiated =
        match handshake::accept(&hello, Features::daemon_default(), authorized, shutting_down) {
            Ok(n) => n,
            Err(reason) => {
                // Refused, and told why, through the same framing: a client
                // that gets no answer cannot tell a refusal from a hang.
                tracing::info!(?reason, "a handshake was refused");
                conn.queue(&DaemonMsg::HelloErr { reason })?;
                flush(&stream, &mut conn, None).await?;
                return Ok(());
            }
        };
    conn.adopt(negotiated.codec)?;
    let version = match &hello {
        ClientMsg::Hello { client_version, .. } => client_version.clone(),
        _ => String::new(),
    };

    let (wake, mut woken) = mpsc::channel::<()>(WAKE_SLOTS);
    let lanes = Rc::new(RefCell::new(Lanes::default()));
    let queued = Rc::new(Cell::new(0usize));
    let (id_tx, id_rx) = oneshot::channel();
    to_loop
        .send(Incoming::Handshook {
            negotiated,
            version,
            handle: Handle { lanes: Rc::clone(&lanes), wake, queued: Rc::clone(&queued) },
            id: id_tx,
        })
        .map_err(|_| Error::protocol("the daemon stopped during a handshake".to_owned()))?;
    let client = id_rx
        .await
        .map_err(|_| Error::protocol("the daemon never issued a client id".to_owned()))?;

    // From here on the daemon knows this client, so every way out of this
    // function goes through `Gone`: a connection that ended without telling
    // the loop leaves a client attached to a session nothing will ever write
    // to again, and its lanes filling for nobody.
    let hello_ok = handshake::hello_ok(&negotiated, crate::DAEMON_VERSION, client);
    let sent = match conn.queue(&hello_ok) {
        Ok(_) => flush(&stream, &mut conn, Some(&mut woken)).await,
        Err(e) => Err(e),
    };
    let why = match sent {
        Ok(()) => {
            queued.set(conn.queued_bytes());
            serve_client(
                &stream, &mut conn, &mut buf, &mut woken, &lanes, &queued, &to_loop, client,
            )
            .await
        }
        Err(e) => format!("the connection failed on write: {e}"),
    };
    let _ = to_loop.send(Incoming::Gone { client: Some(client), why });
    Ok(())
}

/// One handshaken client, until its connection ends. Returns why it ended.
///
/// Infallible by signature on purpose: the caller sends `Gone` with whatever
/// this returns, and an `Err` propagated out of here with `?` used to skip
/// that send.
#[allow(clippy::too_many_arguments)]
async fn serve_client(
    stream: &UnixStream,
    conn: &mut Connection,
    buf: &mut [u8],
    woken: &mut mpsc::Receiver<()>,
    lanes: &RefCell<Lanes>,
    queued: &Cell<usize>,
    to_loop: &mpsc::UnboundedSender<Incoming>,
    client: ClientId,
) -> String {
    loop {
        tokio::select! {
            nudge = woken.recv() => {
                if nudge.is_none() {
                    return "the daemon closed this connection".to_owned();
                }
                // Drain the lanes rather than one message per wake: a wake is
                // a fact about the lanes, not a message, and the loop may have
                // queued several behind one of them.
                loop {
                    let Some(msg) = lanes.borrow_mut().pop() else { break };
                    match conn.queue(&msg) {
                        Ok(Queued::Dropped) => {
                            tracing::debug!(?client, "the outbound frame queue was dropped");
                        }
                        Ok(Queued::Ok) => {}
                        Err(e) => return format!("a message could not be encoded: {e}"),
                    }
                    // A write that fails ends this connection the same way a
                    // read of zero bytes does — through `Gone`, so the daemon
                    // *learns*.
                    if let Err(e) = flush(stream, conn, Some(woken)).await {
                        return format!("the connection failed on write: {e}");
                    }
                    queued.set(conn.queued_bytes());
                }
            }
            readable = stream.readable() => {
                if let Err(e) = readable {
                    return format!("the connection failed: {e}");
                }
                match stream.try_read(buf) {
                    Ok(0) => return "the client hung up".to_owned(),
                    Ok(n) => conn.feed(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => return format!("the connection failed: {e}"),
                }
                loop {
                    match conn.next_request() {
                        Ok(None) => break,
                        Ok(Some(msg)) => {
                            if to_loop.send(Incoming::Request { client, msg }).is_err() {
                                return "the daemon stopped".to_owned();
                            }
                        }
                        Err(e) => {
                            // A protocol error is this client's problem and
                            // nobody else's: tell it, and **end its
                            // connection**. Continuing was the bug: the bad
                            // header was never consumed, so every later read
                            // re-reported it, and the reader's buffer grew
                            // with whatever the client kept sending.
                            let _ = conn.queue(&DaemonMsg::Error {
                                code: artm_proto::ErrorCode::InvalidRequest,
                                text: e.to_string(),
                            });
                            let _ = flush(stream, conn, Some(woken)).await;
                            return format!("a protocol error: {e}");
                        }
                    }
                }
            }
        }
    }
}

/// Push whatever is queued, waiting for writability as often as it takes.
///
/// Each wait is bounded by [`FLUSH_STALL`], and by the loop dropping this
/// connection (its wake channel closing), so a client that has stopped
/// reading cannot hold its task here forever. A wake that arrives meanwhile is
/// consumed and forgotten, which is safe: every caller drains the lanes
/// completely after a flush, and a wake says only that the lanes are not
/// empty.
async fn flush(
    stream: &UnixStream,
    conn: &mut Connection,
    mut woken: Option<&mut mpsc::Receiver<()>>,
) -> Result<()> {
    loop {
        match conn.flush_to(&mut TryWrite(stream))? {
            FlushState::Drained => return Ok(()),
            FlushState::WouldBlock => {
                if !conn.wants_write() {
                    return Ok(());
                }
                let stall = tokio::time::sleep(FLUSH_STALL);
                tokio::pin!(stall);
                loop {
                    tokio::select! {
                        writable = stream.writable() => {
                            writable.map_err(Error::Io)?;
                            break;
                        }
                        () = &mut stall => {
                            return Err(Error::protocol(format!(
                                "the client took nothing for {}s",
                                FLUSH_STALL.as_secs()
                            )));
                        }
                        nudge = async {
                            match woken.as_deref_mut() {
                                Some(w) => w.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if nudge.is_none() {
                                return Err(Error::protocol(
                                    "the daemon closed this connection while a write was stuck"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Run a daemon on a current-thread runtime with a `LocalSet`.
///
/// The `LocalSet` is the point: every task here is `!Send` by construction —
/// the provider's future is, and so is `artm-run`'s `DispatchFuture` — and
/// `spawn_local` is what keeps that from requiring a lock around session state.
pub fn block_on_serve(
    daemon: Daemon,
    lock: SingleInstance,
    cfg: ServeConfig,
    deferred: mpsc::UnboundedReceiver<Deferred>,
    removals: mpsc::UnboundedReceiver<crate::remove::Outcome>,
    samples: mpsc::UnboundedReceiver<crate::changes::Sample>,
) -> Result<()> {
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(Error::Io)?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, serve(daemon, lock, cfg, deferred, removals, samples))
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key, PaneId};

    fn delta_msg() -> DaemonMsg {
        DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(PaneId::from_parts(0, 1), artm_grid::GridDelta::default())],
            focus: PaneId::from_parts(0, 1),
        }
    }

    /// What `dispatch` reads off a message before it hands it to a lane. A
    /// frame advances every pane it carries by one; a snapshot of the live
    /// viewport replaces that pane's baseline outright.
    #[test]
    fn a_frame_advances_the_panes_it_carries_and_a_window_of_history_advances_nothing() {
        assert_eq!(
            Adopt::of(&delta_msg()),
            Adopt::Frame(vec![PaneId::from_parts(0, 1)]),
            "a frame names its panes so committing it costs no clone"
        );
        assert_eq!(Adopt::of(&DaemonMsg::Detached), Adopt::Nothing);

        let size = artm_core::Size::new(8, 2);
        let grid = artm_grid::Grid::with_size(size);
        let live = DaemonMsg::Snapshot {
            pane: PaneId::from_parts(0, 1),
            grid: Box::new(grid.snapshot(artm_core::Region::viewport(size))),
        };
        assert!(matches!(Adopt::of(&live), Adopt::Snapshot { .. }));

        let mut window = grid.snapshot(artm_core::Region::viewport(size));
        window.region.top = -4;
        window.region.bot = -2;
        let history =
            DaemonMsg::Snapshot { pane: PaneId::from_parts(0, 1), grid: Box::new(window) };
        assert_eq!(
            Adopt::of(&history),
            Adopt::Nothing,
            "a window of history is drawn beside the live grid, not in place of it"
        );
    }

    /// A client whose reliable lane overflows loses its connection, and the
    /// daemon stops holding anything for it. Without this the only two
    /// remaining options are to grow the daemon's memory for a client that has
    /// stopped reading, or to lose a state change and leave its view wrong
    /// indefinitely.
    #[test]
    fn a_client_the_daemon_will_not_buffer_for_is_disconnected_and_forgotten() {
        let mut daemon = crate::daemon::tests::idle_daemon();
        let client = daemon.admit(
            Negotiated {
                features: Features::daemon_default(),
                codec: artm_proto::Codec::Postcard,
                proto_minor: artm_proto::PROTO_MINOR,
            },
            "test".into(),
            0,
        );
        let (wake, _held) = mpsc::channel::<()>(WAKE_SLOTS);
        let mut handles = HashMap::new();
        handles.insert(
            client,
            Handle {
                // A lane that holds about one message, so the test does not
                // have to write two megabytes to make the point.
                lanes: Rc::new(RefCell::new(Lanes::new(300))),
                wake,
                queued: Rc::new(Cell::new(0)),
            },
        );

        let wordy =
            || DaemonMsg::Error { code: artm_proto::ErrorCode::Internal, text: "x".repeat(200) };
        dispatch(&mut daemon, &mut handles, vec![Out { to: client, msg: wordy() }]);
        assert!(handles.contains_key(&client), "the first one fits");
        dispatch(&mut daemon, &mut handles, vec![Out { to: client, msg: wordy() }]);
        assert!(!handles.contains_key(&client), "the second one ends the connection");
        assert!(daemon.clients.get(client).is_none(), "and the daemon forgets it");
    }

    #[test]
    fn the_frame_interval_is_floored_and_rises_when_nothing_is_running() {
        let daemon = crate::daemon::tests::idle_daemon();
        assert_eq!(
            frame_interval(&daemon),
            IDLE_INTERVAL,
            "a daemon with no pane and no client does not need sixty wake-ups a second"
        );
    }

    /// Run `body` on a current-thread runtime with a `LocalSet`, as `serve`
    /// does, and fail rather than hang if it takes longer than ten seconds.
    fn on_the_loop(body: impl std::future::Future<Output = ()>) {
        let runtime =
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async {
            tokio::time::timeout(Duration::from_secs(10), body)
                .await
                .expect("the connection must end, not linger");
        });
    }

    /// A connection task on one end of a socket pair, handshaken, with the
    /// loop's half of it handed back to the test.
    async fn handshaken() -> (mpsc::UnboundedReceiver<Incoming>, UnixStream, Handle, ClientId) {
        use artm_proto::MessageCodec as _;
        use tokio::io::AsyncWriteExt as _;
        let (server, mut client) = UnixStream::pair().expect("a socket pair");
        let (to_loop, mut from_tasks) = mpsc::unbounded_channel();
        tokio::task::spawn_local(async move {
            let _ = run_connection(server, to_loop, true, false).await;
        });
        let hello = handshake::hello(artm_proto::Codec::Postcard, Features::client_default(), "t");
        let mut payload = Vec::new();
        artm_proto::PostcardCodec.encode(&hello, &mut payload).expect("encode");
        let header = artm_proto::FrameHeader::new(
            u32::try_from(payload.len()).expect("small"),
            artm_proto::Codec::Postcard,
        );
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(&payload);
        client.write_all(&bytes).await.expect("write the hello");
        let Some(Incoming::Handshook { handle, id, .. }) = from_tasks.recv().await else {
            panic!("the connection did not complete a handshake");
        };
        let me = ClientId::from_parts(7, 1);
        assert!(id.send(me).is_ok());
        (from_tasks, client, handle, me)
    }

    /// A protocol error ends the connection and the loop is told. It used to
    /// break only the inner loop: the bad header was never consumed, every
    /// later read re-reported it, the reader's buffer grew with whatever the
    /// client sent, and the loop never heard the client was gone.
    #[test]
    fn a_protocol_error_ends_the_connection_and_the_loop_is_told() {
        on_the_loop(async {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut from_tasks, mut client, _handle, me) = handshaken().await;
            // A frame in a codec this connection did not negotiate.
            let header = artm_proto::FrameHeader::new(2, artm_proto::Codec::Json);
            let mut bytes = header.encode().to_vec();
            bytes.extend_from_slice(b"{}");
            client.write_all(&bytes).await.expect("write");
            match from_tasks.recv().await {
                Some(Incoming::Gone { client: Some(c), why }) => {
                    assert_eq!(c, me);
                    assert!(why.contains("protocol"), "{why}");
                }
                _ => panic!("expected the connection to end with Gone"),
            }
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.expect("the socket closes");
            assert!(!rest.is_empty(), "after telling the client why");
        });
    }

    /// A client that stops reading is let go when the loop drops it. Its task
    /// used to wait in `writable()` forever, holding the socket and never
    /// sending `Gone`.
    #[test]
    fn a_client_that_stops_reading_is_let_go_when_the_loop_drops_it() {
        on_the_loop(async {
            let (mut from_tasks, client, handle, me) = handshaken().await;
            let big =
                DaemonMsg::Passthrough { pane: PaneId::from_parts(0, 1), bytes: vec![0; 1 << 20] };
            assert!(matches!(handle.lanes.borrow_mut().push(big), Push::Queued));
            handle.wake.try_send(()).expect("a wake");
            // Long enough for the task to be stuck on a socket nobody reads.
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            // What `dispatch` does to a client it will not buffer for.
            drop(handle);
            match from_tasks.recv().await {
                Some(Incoming::Gone { client: Some(c), .. }) => assert_eq!(c, me),
                _ => panic!("expected the connection to end with Gone"),
            }
            drop(client);
        });
    }

    /// The state file is rewritten only when the state changed.
    #[test]
    fn the_state_file_is_written_only_when_something_changed() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("artmd-saver-{}-{n}", std::process::id()));
        let cfg = ServeConfig {
            runtime_dir: dir.clone(),
            state_dir: dir.clone(),
            session_name: "t".to_owned(),
            loader: artm_config::Loader::new(artm_config::Paths::rooted(&dir)),
        };
        on_the_loop(async {
            let mut daemon = crate::daemon::tests::idle_daemon();
            let mut writer = Saver::default();
            let file = persist::state_file(&dir, "t");
            writer.save_now(&daemon, &cfg).await;
            assert!(file.exists(), "the first save writes");
            std::fs::remove_file(&file).expect("remove");
            writer.save_now(&daemon, &cfg).await;
            assert!(!file.exists(), "nothing changed, so nothing was written");

            let state = persist::State { next_run_slot: 5, ..persist::State::default() };
            daemon.restore(&state, 0);
            writer.save_now(&daemon, &cfg).await;
            assert!(file.exists(), "a change is written");
            assert_eq!(persist::load(&dir, "t", 0).state.next_run_slot, 5);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
