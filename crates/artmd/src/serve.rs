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
//! sockets and do their own framing; the loop owns the daemon. They talk over
//! channels, and the channel is where backpressure becomes visible:
//!
//! - A full outbound channel for a **delta** is a dropped delta and a snapshot
//!   owed, which is `artm-proto`'s rule.
//! - A full outbound channel for a **state transition** is a disconnect. A
//!   transition is not droppable, and a client that cannot be told about one
//!   has a view that will be wrong indefinitely; dropping the connection is
//!   the honest outcome, and the client reconnects and resyncs.
//!
//! The alternative — awaiting the send — would stall every session in the
//! process behind one client on a stalled ssh link.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use artm_core::{ClientId, Error, Result};
use artm_proto::{AnyCodec, ClientMsg, DaemonMsg, Features, FlushState, Negotiated, handshake};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::conn::{Connection, Queued, peer_is_us};
use crate::daemon::{Daemon, Out};
use crate::lock::SingleInstance;
use crate::persist;
use crate::runs::Deferred;

/// How many messages may be queued for one client before the rules above
/// apply.
///
/// Frames, not bytes: the byte budget lives in the connection's
/// [`FrameWriter`](artm_proto::FrameWriter), one layer closer to the socket.
/// This bound exists so a message cannot sit in a channel that the daemon
/// cannot see the depth of.
const OUTBOUND_FRAMES: usize = 256;

/// How often state is written to disk while anything is running.
const SAVE_INTERVAL: Duration = Duration::from_secs(10);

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
    tx: mpsc::Sender<DaemonMsg>,
    /// Bytes the connection task still has queued for the socket. Shared
    /// rather than reported, which costs nothing on one thread and means the
    /// frame logic reads a real number instead of an estimate.
    queued: Rc<Cell<usize>>,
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
                    daemon.note_queue(*client, handle.queued.get());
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
                save(&daemon, &cfg);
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

    save(&daemon, &cfg);
    daemon.stop_children();
    // The connection tasks hold the only other references to the sockets, and
    // they end when their channels close, which is now.
    drop(handles);
    tracing::info!("artmd is stopping");
    Ok(())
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
        let queued =
            handles.values().any(|h| h.tx.capacity() < OUTBOUND_FRAMES || h.queued.get() > 0);
        if !queued {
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

fn save(daemon: &Daemon, cfg: &ServeConfig) {
    if let Err(e) = persist::save(&cfg.state_dir, &daemon.state_snapshot(now_ms())) {
        tracing::warn!(error = %e, "daemon state was not written");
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

/// The two backpressure rules live here, because this is the only place that
/// can see both what the message is and whether it fits.
fn dispatch(daemon: &mut Daemon, handles: &mut HashMap<ClientId, Handle>, out: Vec<Out>) {
    let mut gone = Vec::new();
    for o in out {
        let Some(handle) = handles.get(&o.to) else { continue };
        let droppable = is_droppable(&o.msg);
        match handle.tx.try_send(o.msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(msg)) => {
                if droppable {
                    tracing::debug!(to = ?o.to, "a frame was dropped for a client that is behind");
                    daemon.owe_snapshot(o.to, panes_of(&msg));
                } else {
                    tracing::warn!(
                        to = ?o.to,
                        "a client could not be told about a state change; disconnecting it"
                    );
                    gone.push(o.to);
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => gone.push(o.to),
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

/// Whether losing this message costs a frame or costs the truth.
fn is_droppable(msg: &DaemonMsg) -> bool {
    match msg {
        DaemonMsg::FrameDelta { .. } | DaemonMsg::Passthrough { .. } => true,
        // An event batch is droppable only if every event in it is. One
        // transition in the batch makes the batch non-droppable, which is what
        // "transitions are never droppable" has to mean once events are
        // coalesced.
        DaemonMsg::Events(events) => events.iter().all(|e| match &e.payload {
            artm_proto::Payload::Run(r) => r.is_droppable(),
            _ => false,
        }),
        _ => false,
    }
}

/// The panes a dropped frame was carrying, which are the panes now owed a
/// snapshot.
fn panes_of(msg: &DaemonMsg) -> Vec<artm_core::PaneId> {
    match msg {
        DaemonMsg::FrameDelta { panes, .. } => panes.iter().map(|(p, _)| *p).collect(),
        DaemonMsg::Passthrough { pane, .. } => vec![*pane],
        _ => Vec::new(),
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
                flush(&stream, &mut conn).await?;
                return Ok(());
            }
        };
    conn.adopt(negotiated.codec)?;
    let version = match &hello {
        ClientMsg::Hello { client_version, .. } => client_version.clone(),
        _ => String::new(),
    };

    let (tx, mut rx) = mpsc::channel::<DaemonMsg>(OUTBOUND_FRAMES);
    let queued = Rc::new(Cell::new(0usize));
    let (id_tx, id_rx) = oneshot::channel();
    to_loop
        .send(Incoming::Handshook {
            negotiated,
            version,
            handle: Handle { tx, queued: Rc::clone(&queued) },
            id: id_tx,
        })
        .map_err(|_| Error::protocol("the daemon stopped during a handshake".to_owned()))?;
    let client = id_rx
        .await
        .map_err(|_| Error::protocol("the daemon never issued a client id".to_owned()))?;

    conn.queue(&handshake::hello_ok(&negotiated, crate::DAEMON_VERSION, client))?;
    flush(&stream, &mut conn).await?;
    queued.set(conn.queued_bytes());

    let why = loop {
        tokio::select! {
            outbound = rx.recv() => {
                match outbound {
                    None => break "the daemon closed this connection".to_owned(),
                    Some(msg) => {
                        if conn.queue(&msg)? == Queued::Dropped {
                            tracing::debug!(?client, "the outbound queue was dropped");
                        }
                        flush(&stream, &mut conn).await?;
                        queued.set(conn.queued_bytes());
                    }
                }
            }
            readable = stream.readable() => {
                readable.map_err(Error::Io)?;
                match stream.try_read(&mut buf) {
                    Ok(0) => break "the client hung up".to_owned(),
                    Ok(n) => conn.feed(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => break format!("the connection failed: {e}"),
                }
                loop {
                    match conn.next_request() {
                        Ok(None) => break,
                        Ok(Some(msg)) => {
                            if to_loop.send(Incoming::Request { client, msg }).is_err() {
                                return Ok(());
                            }
                        }
                        Err(e) => {
                            // A protocol error is this client's problem and
                            // nobody else's: tell it, and end its connection.
                            let _ = conn.queue(&DaemonMsg::Error {
                                code: artm_proto::ErrorCode::InvalidRequest,
                                text: e.to_string(),
                            });
                            let _ = flush(&stream, &mut conn).await;
                            break;
                        }
                    }
                }
            }
        }
    };

    let _ = to_loop.send(Incoming::Gone { client: Some(client), why });
    Ok(())
}

/// Push whatever is queued, waiting for writability as often as it takes.
async fn flush(stream: &UnixStream, conn: &mut Connection) -> Result<()> {
    loop {
        match conn.flush_to(&mut TryWrite(stream))? {
            FlushState::Drained => return Ok(()),
            FlushState::WouldBlock => {
                if !conn.wants_write() {
                    return Ok(());
                }
                stream.writable().await.map_err(Error::Io)?;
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
    use artm_core::{Key, PaneId, RunId};
    use artm_proto::{Event, Payload, Reason, RunEvent};

    fn delta_msg() -> DaemonMsg {
        DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(PaneId::from_parts(0, 1), artm_grid::GridDelta::default())],
            focus: PaneId::from_parts(0, 1),
        }
    }

    fn event(payload: Payload) -> Event {
        Event { seq: 1, ts_ms: 0, payload }
    }

    #[test]
    fn a_frame_is_droppable_and_a_transition_is_not() {
        assert!(is_droppable(&delta_msg()));
        assert!(!is_droppable(&DaemonMsg::Detached));
        let transition = Payload::Run(RunEvent::StateChanged {
            run: RunId::from_parts(0, 1),
            from: artm_core::TaskState::Working,
            to: artm_core::TaskState::AwaitingInput,
            confidence: artm_core::Confidence::Certain,
            reason: Reason::ModelAsked,
            duration_in_prev_ms: 1,
            urgency: artm_core::Urgency::High,
        });
        assert!(!is_droppable(&DaemonMsg::Events(vec![event(transition)])));
    }

    /// Coalescing is what makes this subtle: a batch is only droppable if
    /// everything in it is, or a transition would be lost inside a batch of
    /// metrics.
    #[test]
    fn a_batch_of_metrics_is_droppable_until_a_transition_joins_it() {
        let metrics = RunEvent::Metrics {
            run: RunId::from_parts(0, 1),
            cpu_pct: 1.0,
            cpu_ewma: 1.0,
            rss_bytes: 1,
            children: 0,
            out_bytes: 0,
            idle_ms: 0,
        };
        let batch = vec![event(Payload::Run(metrics.clone())), event(Payload::Run(metrics))];
        assert!(is_droppable(&DaemonMsg::Events(batch.clone())));

        let mut with_transition = batch;
        with_transition.push(event(Payload::Run(RunEvent::Finished {
            run: RunId::from_parts(0, 1),
            code: Some(0),
            signal: None,
            outcome: artm_core::OutcomeClass::Success,
            duration_ms: 1,
            worktree_dirty: false,
        })));
        assert!(!is_droppable(&DaemonMsg::Events(with_transition)));
    }

    #[test]
    fn a_dropped_frame_names_the_panes_that_are_now_owed_a_snapshot() {
        assert_eq!(panes_of(&delta_msg()), vec![PaneId::from_parts(0, 1)]);
        assert!(panes_of(&DaemonMsg::Detached).is_empty());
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
}
