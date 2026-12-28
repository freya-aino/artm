//! The attach loop: the one place every other module in this crate meets.
//!
//! Everything this loop needs was built and tested before it existed — the
//! handshake in [`crate::client`], delta application in [`crate::mirror`],
//! compositing in [`crate::paint`], the layout in [`crate::workbench`], the
//! modal input layer in [`crate::keys`], the roster in [`crate::status`] — and
//! `artm attach` still returned `Error::Unsupported`, because nothing drove
//! them off one poll. This module is that driver and nothing else: it owns no
//! terminal state, no protocol knowledge and no layout arithmetic of its own.
//!
//! Seven decisions, each of which is a thing the loop could plausibly have done
//! differently:
//!
//! - **One poll, two descriptors, no threads.** [`Driver`] waits on the
//!   terminal and the socket together and says which woke it. There is no
//!   reader thread, so there is no channel between it and the painter and no
//!   lock around the mirror — the same stance `artmd` takes with its
//!   `LocalSet`, for the same reason.
//! - **No signal handler.** `SIGWINCH` would be the obvious way to learn about
//!   a resize, and `rustix`'s `sigaction` is `unsafe`, which this crate forbids
//!   outright. So the size is re-measured on every wake and the poll has a
//!   [`IDLE_TICK`] ceiling, which bounds how long a resize can go unnoticed to
//!   one tick. That is a real cost — a resize is not instant — and it is
//!   written down here rather than discovered.
//! - **The daemon's session is sized to the *view*, not to the terminal.** The
//!   pane layout is the client's; the daemon knows nothing about it and lays
//!   its own panes out across whatever size it was given. Sending the
//!   terminal's full width would mean the program in that pane wrapped its
//!   lines at a column the user cannot see, which is
//!   [`Workbench::view_size`]'s whole reason for existing.
//! - **A lease is derived from a fact or left `Unknown`.** Nothing on the wire
//!   carries artm-shell's `Holder` ([`crate::workbench`] explains the gap), so
//!   this loop refuses to type into a pane that has a run in it. A pane with
//!   *no* run has no agent driving it, and that is a fact out of
//!   [`PaneSummary::run`] rather than a guess, so typing there claims the shell
//!   and works. The consequence is deliberate and visible: attach to a session
//!   you made with `artm new` and you can type; attach to a pane a run owns and
//!   the status row says artm will not type blind.
//! - **The selection is a model and this is its driver.** The mouse arrives
//!   here and nothing else does: [`crate::select`] holds anchor, head and phase
//!   and answers in rects and text, and this loop turns reports into
//!   [`Selection::begin`]/[`extend`](Selection::extend)/[`settle`](Selection::settle),
//!   asks for the highlight and hands the text to the backend. Keeping the
//!   arithmetic out of the loop is what makes it testable without a terminal;
//!   keeping the *terminal* out of the model is why a settled selection leaves
//!   its text in `Attachment::copy_request` for the pass to perform rather
//!   than copying where the gesture finishes.
//! - **Everything drawn over the panes is an overlay, and at most one is
//!   open.** The which-key panel, the event log, the dashboard, a prompt and a
//!   picker are all drawn over the panes by [`crate::paint`], and which one is
//!   up is a single `Option<Overlay>` rather than a flag apiece — so "both
//!   open" is not a state this loop can be in, and no handler has to remember
//!   to close the other. No panel is stored; each is laid out every frame from
//!   what it is a view of. The one distinction between them is
//!   [`Overlay::captures`]: the three views are dismissed by the next
//!   keystroke, which still does its job, while a prompt and a picker take the
//!   keyboard until they are answered. [`crate::views`] explains why an overlay
//!   rather than a pane; [`crate::prompt`] explains why capture is allowed to
//!   override even the passthrough list.
//! - **The session's layout is the daemon's, and a window is never guessed.**
//!   Tabs, `d` on a shell and `<C-w>` in the view are [`ClientMsg::SetLayout`]
//!   and nothing else: the client holds no layout tree for the session, so it
//!   names a window out of the last `Attached` (`Attachment::layout_target`)
//!   and lets the daemon's reply be the truth. The split, close, zoom and swap
//!   keys went on 2026-12-28: this client draws one view, so they changed a
//!   layout nobody could see.
//! - **artm never moves the view by itself.** The cursor is placed once when
//!   a client attaches (`Attachment::place`) and then only the user moves it;
//!   `n` and `N` walk the inbox ([`crate::status::Roster::inbox`]) across
//!   every project, attaching to another one when that is where the next item
//!   is.
//! - **A scrolled pane is the view's state, and leaving copy mode ends it.**
//!   The rows above a pane's viewport come from the daemon on request and live
//!   in [`crate::mirror`]; this loop decides *when* to ask. `<C-u>`, `<C-d>`,
//!   `g g` and `G` in copy mode move the view, a delta under a scrolled pane
//!   makes the loop ask for its window again, and leaving the modes that read
//!   history puts every scrolled pane back on the live viewport — because the
//!   next keystroke in insert mode goes to the pane, and typing into a screen
//!   artm is not showing is the one thing a scrolled terminal must not allow.
//! - **An unimplemented action says so on the status row.** The default keymap
//!   binds well over a hundred chords and this loop serves a couple of dozen.
//!   The rest report their own name rather than doing nothing, because a key
//!   that silently does nothing is indistinguishable from a key artm failed to
//!   receive.

use std::time::{Duration, Instant};

use artm_core::{Dir, Error, Pos, Result, RunId, SessionId, Size, TaskState, WindowId};
use artm_proto::{
    ClientMsg, DaemonMsg, Event, LayoutOp, PaneSummary, Payload, RunAction, RunEvent, ScrollTarget,
    SessionSnapshot,
};
use artm_term::{RenderBackend, TermCaps};

use artm_config::Mode;

use crate::client::Client;
use crate::copy::{self, Motion, Shape, Toward, Visual};
use crate::keys::{Dispatch, InputRouter};
use crate::mirror::Mirror;
use crate::paint::{Painter, StyledLine};
use crate::pending::Listing;
use crate::picker::{Choice, Picked, Picker};
use crate::prompt::{Answer, Confirm, Prompt};
use crate::select::{Phase, Selection};
use crate::spaces::Spaces;
use crate::status::{Roster, StateGlyph, tabs};
use crate::transport::Duplex;
use crate::tree::AgentTree;
use crate::workbench::{LeaseView, PaneRole, Workbench};

/// The longest the loop sleeps with nothing happening.
///
/// It is not a frame budget — a frame is drawn when something arrives, not on a
/// clock — it is the ceiling on how stale the measured terminal size can be,
/// because a resize is noticed by re-measuring rather than by a signal. See the
/// module doc.
pub const IDLE_TICK: Duration = Duration::from_millis(100);

/// How often this client asks which worktrees have changes in them.
///
/// Five seconds, against the daemon's own fifteen-second sampling debounce. The
/// two clocks are deliberately different and deliberately in this order: asking
/// three times per sample costs one bare message and one small list, and it
/// means a sample that lands just after a poll is on screen within five seconds
/// rather than within thirty. Asking *less* often than the daemon samples would
/// make the client the slower of the two, which is the one arrangement where
/// neither interval explains what the user sees.
///
/// It is the only thing in this loop on a clock of its own, and it is a poll
/// because git pushes nothing — see
/// [`artm_proto::ClientMsg::ListWorktreeChanges`].
pub const CHANGES_POLL: Duration = Duration::from_secs(5);

/// A wake deadline that only ever moves **earlier**.
///
/// Taken from the reference ([herdr-review.md](../../../herdr-review.md)
/// §3.11), whose own test name is the whole argument:
/// *`incoming_events_do_not_postpone_timer_deadline`*. A deadline is the
/// **minimum** of the one already set and the one being asked for, and
/// absorbing an event does not touch it at all.
///
/// The failure it prevents is "the UI stops updating while input keeps
/// arriving", and for a terminal multiplexer that is its own agent harness
/// that is not a hypothetical: an agent streaming output wakes this loop
/// continuously, and a deadline that each wake pushed out by its own interval
/// would be a deadline that never arrives for exactly as long as the agent
/// keeps talking — which is exactly as long as there is something to show.
///
/// The one deadline it currently carries is
/// [`crate::status::DAMP_DEADLINE`]'s, which makes the hazard concrete: the
/// damping holds a *quiet* transition, and the thing most likely to keep this
/// loop busy while it is held is another run making noise.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Timer {
    at: Option<Instant>,
}

impl Timer {
    /// Ask to be woken by `at`, or earlier if something already wanted that.
    ///
    /// Never later. A second caller asking for a later time is told nothing
    /// and changes nothing, which is the property the whole type exists for.
    pub fn request(&mut self, at: Instant) {
        self.at = Some(match self.at {
            Some(cur) => cur.min(at),
            None => at,
        });
    }

    /// The deadline as it stands.
    #[must_use]
    pub const fn deadline(&self) -> Option<Instant> {
        self.at
    }

    /// Forget the deadline, once whatever wanted it has been served.
    pub fn clear(&mut self) {
        self.at = None;
    }

    /// How long to wait, given a ceiling the loop has of its own.
    ///
    /// Zero when the deadline has passed, so the next pass runs immediately
    /// rather than sleeping through a deadline it has already missed.
    #[must_use]
    pub fn wait(&self, now: Instant, ceiling: Duration) -> Duration {
        match self.at {
            Some(at) => at.saturating_duration_since(now).min(ceiling),
            None => ceiling,
        }
    }
}

/// The read timeout the socket wants once the loop owns it.
///
/// Not [`crate::cli::REPLY_TIMEOUT`]: past the handshake and the `Attach` there
/// is no reply to wait for, and every message is unsolicited. The loop's own
/// poll decides how long to wait, so this is only a backstop against a wake
/// that turned out to carry no whole frame — ten seconds of that would freeze
/// the screen, and a quarter of a second is invisible.
pub const LOOP_READ_TIMEOUT: Duration = Duration::from_millis(250);

/// How long a note stays on the status row before it expires.
///
/// Five seconds: long enough to read a sentence the user did not expect, short
/// enough that one they have already acted on is gone before it can be mistaken
/// for a fresh one. Served by [`Timer`] rather than by the idle tick, so a note
/// on an otherwise silent client disappears when it said it would rather than
/// up to [`IDLE_TICK`] later.
pub const NOTE_TTL: Duration = Duration::from_secs(5);

/// How long after an Enter an agent's `Working` still counts as the answer to
/// it, for `ui.agent_steps_aside`. Long enough for a harness that reports
/// through a hook process; short enough that an agent picking work up on its
/// own a minute later does not take the view off you.
pub const STEP_ASIDE_WITHIN: Duration = Duration::from_secs(3);

/// How much terminal input is read at a time.
///
/// A read size and not a cap: a larger paste simply takes more reads, and the
/// router is fed each chunk in order.
const INPUT_CHUNK: usize = 4096;

/// How many places `N` can walk back through. See `Attachment::jump_awaiting`.
const TRAIL_MAX: usize = 64;

/// Why the loop stopped.
///
/// Every variant is an orderly end. A failure comes back as an [`Error`]
/// instead, so a caller can tell "the user pressed `d`" from "the socket died"
/// without matching on a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// The user detached, or the daemon confirmed a detach. Every run keeps
    /// going, which is the whole point of the daemon.
    Detached,
    /// The user killed the session from inside it.
    SessionKilled,
    /// The daemon hung up: `artm kill-server`, or it died.
    DaemonStopped,
    /// The session's last pane exited, so the session ended with it.
    ///
    /// Carries what ended it, because this is the one exit the user did not
    /// ask for: they typed `exit` in a shell and the whole project went. A
    /// client that simply vanished here would be a second mystery in place of
    /// the freeze this cured — see
    /// [`artm_proto::DetachReason::LastPaneExited`].
    LastPaneExited { pane: artm_core::PaneId, code: Option<i32> },
}

impl Exit {
    /// The line the client prints once the terminal has been restored.
    ///
    /// Owned rather than `&'static str` since
    /// [`Self::LastPaneExited`] arrived: naming the pane and its code is the
    /// whole content of that line, and a static table cannot hold them.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Detached => "detached; the runs keep going (`artm ls` to see them)".to_owned(),
            // The same treatment `Detached` gets, and for the same reason:
            // what ended, and what survived. A bare "the session was killed"
            // leaves a user who has just lost a screenful of agents with no
            // answer to the only question they have -- whether anything else
            // is still running.
            Self::SessionKilled => {
                "the project was killed; its agents and shells went with it (`artm ls` for \
                 anything still running)"
                    .to_owned()
            }
            Self::DaemonStopped => {
                "the daemon stopped, so every project it served ended with it (`artm ls` \
                 will start a new one and find nothing)"
                    .to_owned()
            }
            Self::LastPaneExited { pane, code } => format!(
                "{pane} exited{}; it was the last pane, so the project ended with it",
                match code {
                    Some(c) => format!(" ({c})"),
                    None => String::new(),
                }
            ),
        }
    }
}

/// What is drawn over the panes, and what has the keyboard.
///
/// One value rather than a flag each, which is the whole mechanism behind
/// "two overlays are never both open": see [`Attachment::overlay`]. Opening one
/// is an assignment, which closes whatever was there.
///
/// **Two kinds, and [`Overlay::captures`] is the difference.** The three that
/// *read* — the keymap, the log, the dashboard — name a view and carry nothing,
/// because their panels are laid out from live state every frame rather than
/// stored, and the next keystroke dismisses them and still does its job. The
/// two that *ask* carry the only state there is, the buffer or the row the
/// cursor is on, and they take the keyboard outright until they are answered.
/// The distinction lives here rather than in each handler: the loop's one
/// dispatch asks `captures()` once and routes on the answer, and nothing
/// downstream has to know which variant it is looking at.
#[derive(Debug, PartialEq, Eq)]
pub enum Overlay {
    /// The keymap's own bindings; see [`crate::help`].
    WhichKey,
    /// Recent events, newest first; see [`crate::views::EventLog`].
    EventLog,
    /// Every run in a table, with a cursor; see [`crate::views::Table`].
    ///
    /// A picker underneath, refreshed from the roster every frame and before
    /// every key, so the table is live and `<CR>` takes the run the cursor is
    /// on now rather than the one that was there when it opened.
    Dashboard(Picker),
    /// A line being typed, and what the finished line is for; see
    /// [`crate::prompt`].
    Prompt { prompt: Prompt, intent: Intent },
    /// A yes-or-no question, and what a yes would do; see
    /// [`crate::prompt::Confirm`].
    ///
    /// Beside `Prompt` rather than an `Intent` of it, and the argument for that
    /// is on [`Confirm`] itself: a question is not a
    /// line of text, and a line editor would let the user answer one with a
    /// sentence. `doom` is what has not been sent yet.
    Confirm { confirm: Confirm, doom: Doom },
    /// A list being chosen from; see [`crate::picker`].
    Picker(Picker),
    /// A harness's options being changed for one spawn, and the spawn they
    /// are for; see [`crate::form`]. `<Tab>` on a spawn picker's row.
    Form { form: crate::form::Form, plan: SpawnPlan },
}

impl Overlay {
    /// Whether this overlay takes the keyboard off the keymap and the pane.
    ///
    /// The three views do not: each exists to be dismissed by the key you press
    /// next, and that key still does whatever it does. A prompt and a picker do,
    /// because every key they do not use is a key that would otherwise reach a
    /// shell behind a box the user is reading — `<Esc>` and `<C-c>` included.
    /// See [`crate::prompt`] for why that is correct and why it cannot strand
    /// anybody.
    #[must_use]
    pub const fn captures(&self) -> bool {
        matches!(
            self,
            Self::Prompt { .. }
                | Self::Confirm { .. }
                | Self::Picker(_)
                | Self::Dashboard(_)
                | Self::Form { .. }
        )
    }
}

/// What is selected in the view, and which hand made it.
///
/// **One field, because a keyboard selection and a mouse selection must never
/// both be live.** They disagree by construction — the mouse's ends are screen
/// cells in the pane and the keyboard's are absolute lines of the transcript,
/// so two live selections would highlight one region and yank another — and the
/// cheapest way to keep that from happening is to make it unrepresentable. The
/// *last gesture wins*: pressing `v` replaces whatever the mouse had marked and
/// a mouse press replaces whatever the keyboard had, each by assigning this
/// field. That is the same rule as [`Attachment::overlay`]'s, for the same
/// reason: a field that cannot hold two things cannot be left holding two
/// things by a handler that forgot.
#[derive(Debug, Clone, Copy)]
enum Marked {
    /// A drag in the view. Dropped when the pane's content moves, because
    /// screen cells are all it is anchored to.
    Mouse(Selection),
    /// A visual mode's selection, anchored to absolute lines and so unmoved by
    /// the pane printing underneath it.
    Keys(Visual),
}

/// What a [`Driver::wait`] woke up for.
///
/// Both flags false means the timeout expired, which is a tick rather than an
/// event: see [`Wake::is_idle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wake {
    /// The terminal has bytes to read.
    pub input: bool,
    /// The socket has bytes to read, or has hung up.
    pub wire: bool,
    /// The terminal changed size and said so.
    ///
    /// **What the 100 ms tick used to be the only answer to.** The README said
    /// a resize is noticed by re-measuring on the tick "because `rustix`'s
    /// `sigaction` is `unsafe` and this tree forbids `unsafe` outside
    /// `artm-pty`" -- a true premise with a false conclusion.
    /// `signal_hook::flag::register` is a **safe** function: the unsafety lives
    /// in the lower registry layer, the handler only sets an `AtomicBool`,
    /// which is what makes it sound, and the guard unregisters on drop. The
    /// user-visible cost of the tick was up to 100 ms of wrong-sized, wrapped,
    /// misaligned screen on every resize -- continuous while a window edge is
    /// being dragged.
    ///
    /// The tick stays as the backstop, so a terminal that resizes without
    /// signalling is still noticed, just later.
    pub resized: bool,
}

impl Wake {
    /// Nothing happened; the timeout expired.
    #[must_use]
    pub const fn is_idle(self) -> bool {
        !self.input && !self.wire && !self.resized
    }
}

/// The two descriptors the loop waits on, and the terminal it measures.
///
/// A trait so the loop can be driven by a scripted peer in a unit test. That is
/// not a convenience: a test that polled a real terminal would have to *have*
/// one, and a test that put the suite's own terminal into raw mode to get it is
/// exactly the bug `tests/safety.rs` exists to prevent.
pub trait Driver: std::fmt::Debug {
    /// Wait for either descriptor, or for `timeout` to expire.
    fn wait(&mut self, timeout: Duration) -> Result<Wake>;

    /// Read what the terminal has to say. Returns `0` on end of input, and
    /// only then: a read that was interrupted or found nothing yet (`EINTR`,
    /// `EAGAIN`) is [`Error::WouldBlock`], which the loop ignores. Folding
    /// those into `0` used to detach the user over a stray signal.
    fn read_input(&mut self, buf: &mut [u8]) -> Result<usize>;

    /// The terminal's size now, or `None` where it cannot be measured.
    fn screen_size(&mut self) -> Option<Size>;
}

/// A [`Driver`] over a real terminal and a real socket.
///
/// Both descriptors are owned duplicates. Duplicates because the loop holds the
/// `Client` by `&mut` and could not also borrow the socket out of it, and owned
/// because a poll keyed on a borrowed descriptor number is the class of bug
/// artm-term's panic hook was rewritten to remove.
///
/// It puts nothing into raw mode and changes no terminal attribute: the only
/// `tcsetattr` in the client is artm-term's, under a `TtyGuard`.
#[derive(Debug)]
pub struct Terminal {
    tty: std::os::fd::OwnedFd,
    wire: std::os::fd::OwnedFd,
    /// Set by the `SIGWINCH` handler. See [`Wake::resized`].
    ///
    /// `None` when the registration failed, which is not worth refusing an
    /// attachment over: the tick is the backstop and a client that re-measures
    /// within 100 ms is the behaviour this tree shipped for its whole life.
    winch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Unregisters on drop, which is why it is held rather than discarded: a
    /// handler that outlived the flag it writes to would be writing into a
    /// freed allocation.
    _winch_guard: Option<signal_hook::SigId>,
}

impl Terminal {
    /// Wrap a duplicate of the terminal and a duplicate of the socket.
    ///
    /// Registers a `SIGWINCH` flag, so a resize interrupts the poll rather than
    /// waiting out the tick. **No `unsafe` at this call site or anywhere below
    /// it in this tree**: `flag::register` encapsulates it, and the handler
    /// does nothing but store `true`.
    #[must_use]
    pub fn new(tty: std::os::fd::OwnedFd, wire: std::os::fd::OwnedFd) -> Self {
        let winch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = signal_hook::flag::register(
            signal_hook::consts::SIGWINCH,
            std::sync::Arc::clone(&winch),
        )
        .ok();
        Self { tty, wire, winch: guard.is_some().then_some(winch), _winch_guard: guard }
    }

    /// Take the resize flag, if a resize was signalled since it was last read.
    fn took_winch(&self) -> bool {
        self.winch.as_ref().is_some_and(|f| f.swap(false, std::sync::atomic::Ordering::Relaxed))
    }
}

impl Driver for Terminal {
    fn wait(&mut self, timeout: Duration) -> Result<Wake> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds =
            [PollFd::new(&self.tty, PollFlags::IN), PollFd::new(&self.wire, PollFlags::IN)];
        let ts = Timespec {
            tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(timeout.subsec_nanos()),
        };
        // Before the poll as well as after it: a `SIGWINCH` that arrived while
        // the loop was drawing is one the poll will never see, because the
        // handler had already run by the time the wait started.
        let early = self.took_winch();
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => Ok(Wake { resized: early || self.took_winch(), ..Wake::default() }),
            Ok(_) => Ok(Wake {
                input: !fds[0].revents().is_empty(),
                wire: !fds[1].revents().is_empty(),
                resized: early || self.took_winch(),
            }),
            // A signal interrupted the wait -- `SIGWINCH` itself, most often,
            // now that one is handled. Not an error, and the flag says whether
            // it was the one worth re-measuring for.
            Err(rustix::io::Errno::INTR) => {
                Ok(Wake { resized: early || self.took_winch(), ..Wake::default() })
            }
            Err(e) => Err(Error::Io(std::io::Error::from(e))),
        }
    }

    fn read_input(&mut self, buf: &mut [u8]) -> Result<usize> {
        match rustix::io::read(&self.tty, buf) {
            Ok(n) => Ok(n),
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => Err(Error::WouldBlock),
            Err(e) => Err(Error::Io(std::io::Error::from(e))),
        }
    }

    fn screen_size(&mut self) -> Option<Size> {
        let ws = rustix::termios::tcgetwinsize(&self.tty).ok()?;
        if ws.ws_col == 0 || ws.ws_row == 0 {
            // Happens under some CI runners and nested multiplexers. Reporting
            // nothing leaves the last known size in place, which beats resizing
            // the daemon's session to zero.
            return None;
        }
        Some(Size::new(ws.ws_col, ws.ws_row))
    }
}

/// Refuse to attach a terminal to the session that terminal is a pane of.
///
/// `inside` is `$ARTM_SESSION` — [`artm_proto::SESSION_ENV`], exported by the
/// daemon into every pane it spawns — and `target` is what the user named, if
/// anything. The answer is the sentence to refuse with, or `None` to go ahead.
///
/// ## Why this is a refusal and not a repair
///
/// A client attached to the session its own terminal lives in is not merely
/// confusing to look at; it cannot converge, and three separate mechanisms say
/// so. All three were observed before this check existed:
///
/// 1. **The geometry collapses.** The size a client sends the daemon is its
///    *view's* ([`Workbench::view_size`]), about three quarters of its
///    terminal, and the daemon applies that size to the whole session. For a
///    nested client the terminal *is* a pane of that session, so the size it
///    measures is a function of the size it just sent: each round takes another
///    quarter off. Enough rounds from a 240-column terminal and the session is
///    under [`crate::workbench::MIN_COLS`], at which point the nested client
///    stops drawing and stops resizing — and the *outer* client never puts the
///    size back, because `resize_view` fires only when its own terminal
///    changes. The session is stuck small. It takes more rounds than it did
///    when the client sent a third of its terminal, and arrives in the same
///    place.
/// 2. **The pane renders itself.** The nested client draws its view from the
///    grid of the pane it is writing into, so its own frame comes back as
///    content one frame later. That one turns out to converge rather than
///    amplify — the recursion is clipped by the column's width — but what it
///    converges on is a picture of a picture of nothing.
/// 3. **Keystrokes stop reaching a shell.** This is the part a user calls a
///    freeze. The nested client holds the pane's pty in raw mode, so every key
///    the outer client forwards to that pane is read by the *nested client's*
///    input router instead of by a shell. Nothing echoes, nothing runs, and
///    once the pane's shell does eventually exit the daemon answers every
///    further keystroke with "pane … has no child to type into".
///
/// Fixing (1) alone would leave (3), and (3) has no fix: two clients cannot
/// both own one terminal. So the honest answer is the one `tmux` gives.
///
/// ## What is still allowed, and must stay allowed
///
/// Attaching from inside a pane to a **different** session. That is a real
/// workflow — a session per worktree, jumped between from whichever one is
/// open — and it is stable for exactly the reason the nested case is not: the
/// size the inner client sends governs a session whose panes do not include its
/// own terminal, so there is no feedback edge to close.
///
/// The check is keyed on the session *name*, which is what the user types and
/// what the daemon exports. The imprecision that buys: a second daemon on a
/// different `$XDG_RUNTIME_DIR` with a session of the same name is refused
/// although it would have worked. That is a sentence naming its own escape
/// hatch, which is the cheap failure; threading the socket path through the
/// daemon so the comparison could be exact is the expensive one, and it buys
/// nothing for the case anybody actually hits.
#[must_use]
pub fn nesting_refusal(target: Option<&str>, inside: Option<&str>) -> Option<String> {
    // Empty is unset: `spawn_shell` exports the empty string if the session it
    // is spawning into has already gone, and an empty name matches nothing.
    let inside = inside.map(str::trim).filter(|s| !s.is_empty())?;
    let env = artm_proto::SESSION_ENV;
    match target {
        // A different session by name: legitimate, and the whole reason this
        // function takes the target at all rather than refusing on the
        // variable's presence.
        Some(name) if name != inside => None,
        Some(name) => Some(format!(
            "`artm attach {name}` was run inside session {inside:?}, which is that same session: \
             this terminal is one of its panes. Two clients cannot both own it — the session's \
             size collapses and your keystrokes reach the inner client instead of a shell. \
             Attach to a different session (`artm ls` lists them), or detach first. Unsetting \
             ${env} skips this check; nothing further will stop you."
        )),
        None => Some(format!(
            "artm is already running here: this terminal is a pane of session {inside:?}, so a \
             bare `artm` would attach it to the session it is already inside. Two clients cannot \
             both own it — the session's size collapses and your keystrokes reach the inner \
             client instead of a shell. Name a different session instead (`artm ls` lists them, \
             `artm new` makes one), or run this outside artm. Unsetting ${env} skips this check; \
             nothing further will stop you."
        )),
    }
}

/// Every session the daemon holds, for the spaces pane's baseline.
///
/// Before the attach, deliberately: a `ListSessions` sent after it would have
/// to pick its reply out of a stream of unsolicited snapshots. See
/// [`Attachment::set_spaces`].
///
/// An empty list rather than an error when the daemon answers with something
/// else. The spaces pane is orientation, not state the client needs to be
/// correct, and refusing to attach because one sidebar pane would start empty
/// would be the wrong trade by a wide margin.
pub fn list_sessions<D: Duplex>(client: &mut Client<D>) -> Vec<artm_proto::SessionSummary> {
    match client.exchange(&ClientMsg::ListSessions) {
        Ok(DaemonMsg::SessionList(list)) => list,
        _ => Vec::new(),
    }
}

/// The session to attach to, creating one if the daemon has none.
///
/// What a multiplexer does when you type its name: `tmux` and `zellij` both
/// open a session rather than telling you to make one first. The daemon
/// already picks its most recently active session when a client names none —
/// so the only case left is a daemon with nothing in it, and "there is no
/// session to attach to; `artm new` makes one" is a sentence a user can only
/// answer by typing the command artm could have run itself.
///
/// A **named** target that does not exist is still an error. Asking for
/// `review` and silently getting a new empty session instead would be the
/// wrong kind of helpful: the name was the request.
///
/// `Ok(None)` means "let the daemon choose", which is not the same as
/// `Ok(Some(the most recent))` computed here: the daemon's answer is the
/// authoritative one and it may have changed between the listing and the
/// attach.
pub fn session_to_attach<D: Duplex>(
    client: &mut Client<D>,
    target: Option<&str>,
    cwd: Option<&std::path::Path>,
    size: Size,
) -> Result<Option<SessionId>> {
    if let Some(name) = target {
        return crate::cli::resolve_session(client, Some(name));
    }
    let DaemonMsg::SessionList(list) = client.exchange(&ClientMsg::ListSessions)? else {
        return Err(Error::protocol(
            "the daemon answered ListSessions with something else".to_owned(),
        ));
    };
    if !list.is_empty() {
        return Ok(None);
    }
    // The daemon names it from its own template: a client that invented a name
    // here would be a second naming policy to keep in step with the first.
    let reply = client.exchange(&ClientMsg::CreateSession {
        name: None,
        cwd: cwd.map(|p| p.display().to_string()),
        size,
        branch: None,
        from_ref: None,
    })?;
    match reply {
        DaemonMsg::Attached { session, .. } => Ok(Some(session.summary.id)),
        other => Err(Error::protocol(format!(
            "the daemon answered CreateSession with {} rather than the session it made",
            crate::cli::daemon_variant(&other)
        ))),
    }
}

/// `n thing` or `n things`, because "1 agents" reads as a bug in the sentence
/// the user is being asked to trust.
fn plural(n: usize, thing: &str) -> String {
    if n == 1 { format!("1 {thing}") } else { format!("{n} {thing}s") }
}

/// What a finished line of text is for.
///
/// The intent is the loop's and not the editor's: [`crate::prompt`] knows how
/// to read a line and nothing about runs, sessions or branches, which is what
/// keeps it testable without any of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Rename a run in the roster (`run.set_label`).
    Label(RunId),
    /// Type the line into a run's pane (`run.send_prompt`).
    Send(RunId),
    /// Make a session with this name (`session.new`).
    NewSession,
    /// Make a session on a branch of its own (`worktree.new_session`).
    NewWorktreeSession,
    /// Start the configured harness on a branch of its own
    /// (`agent.spawn_in_new_worktree`).
    SpawnOnBranch,
    /// What a harness that was just picked is for (`agent.spawn`): the line
    /// is its task, and an empty one starts it with none.
    SpawnTask(SpawnPlan),
    /// A command line (`:`).
    Command,
    /// A pattern to look for in a pane's history, and which way to walk
    /// (`search.forward`, `search.backward`).
    ///
    /// The pair that closes copy mode: the matcher is
    /// [`copy::Scan`] and the line is this prompt's, which
    /// is the whole reason the capture design was worth having — a search that
    /// came with a line editor of its own would be a second one.
    Search(Toward),
}

/// One spawn on its way out of the picker: which row was picked, the harness
/// it starts, and the option values it starts with -- resolved, a preset's
/// over the harness's defaults, and whatever the form changed over both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPlan {
    /// The picker row's name, a harness's or a preset's: what the picker
    /// opens on next time.
    pub row: String,
    /// The `[[harness]]` to start. Never a preset's name: a preset is
    /// resolved here, and the daemon never needs to know it existed.
    pub harness: String,
    /// The branch `G` asked for.
    pub branch: Option<String>,
    /// Option values by name, in name order.
    pub options: Vec<(String, String)>,
}

/// One option of a harness as the client knows it: its name, the values it
/// takes, and its default. Never the argv it becomes, for the reason the
/// client keeps only the harnesses' names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnOption {
    pub name: String,
    /// Empty means any value.
    pub choices: Vec<String>,
    pub default: Option<String>,
}

impl SpawnOption {
    /// Every harness's options, from the configuration, in name order.
    fn all(
        harnesses: &[artm_config::HarnessSpec],
    ) -> std::collections::BTreeMap<String, Vec<Self>> {
        harnesses
            .iter()
            .map(|h| {
                let options = h
                    .options
                    .iter()
                    .map(|(name, o)| Self {
                        name: name.clone(),
                        choices: o.choices.clone(),
                        default: o.default.clone(),
                    })
                    .collect();
                (h.name.clone(), options)
            })
            .collect()
    }
}

/// What an overlay asked for as it closed.
///
/// A value rather than a call, because the overlay is borrowed from `self`
/// while it answers and the thing it asks for needs all of `self`.
enum Asked {
    Line(Intent, String),
    /// A confirmation answered yes.
    Doom(Doom),
    Choice(Choice),
    /// `<Tab>` on a spawn picker's row: open its options form.
    Edit(Choice),
    /// A finished options form: the values, and the spawn they are for.
    Form(SpawnPlan, Vec<(String, String)>),
}

/// What `d` in the sidebar would close, held while the user is asked.
///
/// One value per kind the cursor can be on, resolved **before** the question is
/// drawn and sent only if the answer is yes. Resolved first on purpose: the
/// question names a run id or a tab number, and a `d` that looked the cursor up
/// again on the way out could act on a row the roster moved underneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Doom {
    /// Kill a session, and with it every agent and every shell in it.
    Project(SessionId),
    /// Close one window of the attached session, and every pane in it.
    Tab(WindowId),
    /// End one run.
    Agent(RunId),
    /// Close one pane of a window.
    Pane { window: WindowId, pane: artm_core::PaneId },
}

/// How badly the status row wants to keep a segment.
///
/// **The inverse of durability.** A segment that is a standing fact about the
/// session -- which tabs exist, what the project is called -- is cheap to lose,
/// because the screen says it anyway and it will still be true next frame. A
/// segment that is a one-off message is expensive to lose, because the status
/// row is the only place it was ever going to appear.
///
/// Ordered lowest-priority first, so `Ord` sorts the droppable ones to the
/// front and [`Segment::compose`] can drop from there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// The onboarding hint, which is the one segment that is furniture until
    /// it has done its job and then is not wanted at all. Below everything.
    ///
    /// The selected run's name and state used to sit here too. It is gone:
    /// with the cursor on a shell it named the last run the cursor had passed,
    /// which reads as a description of what you are looking at. The view's
    /// title and the sidebar row say what is selected, and toasts say what
    /// happened.
    Hint,
    /// The session's name, which the sidebar shows as a project row.
    Session,
    /// The tab ring. A fact about the session that is true all the time.
    Tabs,
    /// Which pane has the keyboard, and on what terms.
    Lease,
    /// How far back a scrolled pane is. Above the standing facts because
    /// without it a scrolled pane is indistinguishable from a hung one.
    Scrolled,
    /// The roster's counts, which are the product's whole signal.
    Roster,
    /// The input mode, which decides what the next keystroke does.
    Mode,
    /// That events were dropped, so every count above is understated.
    Lagged,
    /// The half-typed chord. The user is mid-gesture and this is the only
    /// evidence of it.
    Pending,
    /// What just happened. The loop's notes are a toast now (see
    /// `Painter::set_toast`), so nothing on the live row has this priority;
    /// it stays the highest for a caller that does put a sentence there.
    Note,
}

/// One piece of the status row, with how badly it wants to be there.
/// How a status segment is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Look {
    /// The terminal's own foreground.
    #[default]
    Plain,
    /// Dimmed: a standing fact the screen says anyway.
    Quiet,
    /// Bold, in the terminal's own colours: the mode while typing goes to the
    /// pane, which is the mode nobody needs warning about.
    Strong,
    /// In a colour, for a count whose glyph is a state's.
    Tinted(artm_grid::Color),
    /// A filled chip: reverse video in a colour, padded by a column each side.
    ///
    /// Reverse video and not a background, so a chip is filled on a terminal
    /// that has sixteen colours and no triples — the colour becomes the
    /// background and the terminal's own background becomes the text, which
    /// is the one pairing certain to read on whatever the terminal is.
    Chip(artm_grid::Color),
}

impl Look {
    /// Whether this is a word rather than a count. Two counts sit a space
    /// apart, as the sidebar's tallies do, and a chip is a space from anything
    /// because its fill already separates it; everything else is a `·` apart.
    const fn is_word(self) -> bool {
        matches!(self, Self::Plain | Self::Quiet | Self::Strong)
    }
}

/// One piece of the status row, with how badly the row wants to keep it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub priority: Priority,
    pub text: String,
    pub look: Look,
    /// On the right of the row rather than the left: *where you are*, which
    /// reads from the right edge the way a path does, apart from *what wants
    /// you*, which reads from the left.
    pub right: bool,
}

impl Segment {
    fn new(priority: Priority, text: impl Into<String>) -> Self {
        Self { priority, text: text.into(), look: Look::Plain, right: false }
    }

    const fn look(mut self, look: Look) -> Self {
        self.look = look;
        self
    }

    const fn on_right(mut self) -> Self {
        self.right = true;
        self
    }

    /// What this segment occupies on the row.
    fn shown(&self) -> String {
        match self.look {
            Look::Chip(_) => format!(" {} ", self.text),
            _ => self.text.clone(),
        }
    }

    fn span(&self) -> crate::paint::Span {
        use artm_grid::{Attrs, Color};
        let (fg, attrs) = match self.look {
            Look::Plain => (Color::DEFAULT, Attrs::empty()),
            Look::Quiet => (Color::DEFAULT, Attrs::DIM),
            Look::Strong => (Color::DEFAULT, Attrs::BOLD),
            Look::Tinted(c) => (c, Attrs::empty()),
            // Reverse video, so the chip's text is the terminal's own
            // background on the chip's colour. **Bold only where bold cannot
            // change that colour.** Terminals that draw bold as bright move
            // indices 0-7 to 8-15 *before* reversing, so a bold chip in
            // colour 3 (amber, as the light palette picks it) became a pale
            // bright-yellow field behind white text: the "1 waiting" chip,
            // the one thing that must read from across the room, did not.
            Look::Chip(c) => {
                let brightens = c.as_indexed().is_some_and(|i| i < 8);
                (c, if brightens { Attrs::REVERSE } else { Attrs::REVERSE | Attrs::BOLD })
            }
        };
        crate::paint::Span { text: self.shown(), fg, attrs }
    }

    /// The separator between two neighbours in one zone.
    fn between(a: &Self, b: &Self) -> &'static str {
        let chip = |s: &Self| matches!(s.look, Look::Chip(_));
        if chip(a) || chip(b) || (!a.look.is_word() && !b.look.is_word()) { " " } else { " · " }
    }

    /// How wide one zone is, separators included.
    fn zone_width(zone: &[&Self]) -> usize {
        let text: usize = zone.iter().map(|s| crate::paint::width_of(&s.shown())).sum();
        let seps: usize =
            zone.windows(2).map(|w| crate::paint::width_of(Self::between(w[0], w[1]))).sum();
        text + seps
    }

    /// Join what fits into `cols` display columns, as text.
    ///
    /// [`Self::compose_line`] with the styling dropped, which is what a test
    /// asserts a user would read.
    #[must_use]
    pub fn compose(segments: &[Self], cols: usize) -> String {
        Self::compose_line(segments, cols).text().trim_end().to_owned()
    }

    /// Lay out what fits into `cols` display columns, dropping whole segments
    /// lowest-priority first.
    ///
    /// **Whole segments, and never a cut word.** A row clipped mid-sentence is
    /// worse than one sentence short: the user cannot tell whether the rest
    /// said something that changes its meaning, and
    /// `"the agents pane takes no typ"` reads as a bug rather than as a
    /// refusal. What was dropped is marked with a trailing `…` on the left
    /// zone, so that a short row is visibly short.
    ///
    /// **A note that will not fit beside anything gets the whole row.** A user
    /// who has just pressed a key cares about nothing else that frame, and the
    /// mode indicator is two letters they can rediscover by pressing `<Esc>`.
    ///
    /// The right zone is pushed against the right edge, at least `GAP`
    /// columns clear of the left; the left zone reads from the left edge.
    #[must_use]
    pub fn compose_line(segments: &[Self], cols: usize) -> StyledLine {
        const GAP: usize = 2;
        if cols == 0 || segments.is_empty() {
            return StyledLine::default();
        }
        // `None` once a segment has been dropped, so the surviving ones keep
        // their composed order without being re-sorted back into it.
        let mut keep: Vec<Option<&Self>> = segments.iter().map(Some).collect();
        // Lowest priority first, so the cheapest segment is the first to go.
        // Stable, so two segments of one priority go in composed order.
        let mut order: Vec<usize> = (0..segments.len()).collect();
        order.sort_by_key(|&i| segments[i].priority);

        fn zones<'s>(keep: &[Option<&'s Segment>]) -> (Vec<&'s Segment>, Vec<&'s Segment>) {
            keep.iter().flatten().copied().partition(|s| !s.right)
        }
        let width = |keep: &[Option<&Self>], marker: usize| -> usize {
            let (left, right) = zones(keep);
            let l = Self::zone_width(&left) + marker;
            let r = Self::zone_width(&right);
            if right.is_empty() {
                l
            } else if left.is_empty() && marker == 0 {
                r
            } else {
                l + GAP + r
            }
        };

        let mut dropped = 0usize;
        for &i in &order {
            let marker = usize::from(dropped > 0);
            if width(&keep, marker) <= cols || keep.iter().flatten().count() <= 1 {
                break;
            }
            keep[i] = None;
            dropped += 1;
        }
        let marker = if dropped > 0 { "…" } else { "" };
        let (left, right) = zones(&keep);
        // Still too wide with one segment left: that one segment is a sentence
        // longer than the terminal, so it is clipped rather than dropped --
        // half a refusal beats none, and `clip` marks the cut itself.
        if width(&keep, crate::paint::width_of(marker)) > cols {
            let only: Vec<String> = keep.iter().flatten().map(|s| s.text.clone()).collect();
            let text =
                crate::status::clip(&only.join(" · "), u16::try_from(cols).unwrap_or(u16::MAX));
            return StyledLine::plain(text);
        }

        let mut line = StyledLine::default();
        for (i, s) in left.iter().enumerate() {
            if i > 0 {
                line.push(crate::paint::Span::plain(Self::between(left[i - 1], s)));
            }
            line.push(s.span());
        }
        line.push(crate::paint::Span::plain(marker));
        if !right.is_empty() {
            let used = Self::zone_width(&left) + crate::paint::width_of(marker);
            let pad = cols.saturating_sub(used + Self::zone_width(&right));
            line.push(crate::paint::Span::plain(" ".repeat(pad)));
            for (i, s) in right.iter().enumerate() {
                if i > 0 {
                    line.push(crate::paint::Span::plain(Self::between(right[i - 1], s)));
                }
                line.push(s.span());
            }
        }
        line
    }
}

/// An attached client: the panes, the mirror, the roster and the loop.
#[derive(Debug)]
pub struct Attachment<D: Duplex> {
    client: Client<D>,
    mirror: Mirror,
    roster: Roster,
    /// Every session this daemon holds, for the sidebar's projects.
    spaces: Spaces,
    /// The sidebar's cursor, and the lines it draws.
    tree: AgentTree,
    /// The harnesses this configuration names, for `agent.spawn`.
    ///
    /// The client's copy of the same `[[harness]]` list the daemon read, and
    /// only the names: the client never needs an argv, and a client that
    /// carried one could be tempted to send it.
    harnesses: Vec<String>,
    /// The harnesses among [`Self::harnesses`] that cannot be handed a task,
    /// because they have no `task_args`. The picker marks them, and picking
    /// one starts it with no task rather than asking for one it cannot take.
    taskless: Vec<String>,
    /// Each harness's options, by harness name, for the spawn picker's rows
    /// and its form.
    spawn_options: std::collections::BTreeMap<String, Vec<SpawnOption>>,
    /// The `[[preset]]` entries, listed in the spawn picker after the
    /// harnesses. A preset names option values and nothing that runs.
    presets: Vec<artm_config::PresetSpec>,
    /// The picker row `g` last started -- a harness's name or a preset's --
    /// which the picker opens on next time.
    last_harness: Option<String>,
    /// The branch `G` asked for, held while the harness picker is up.
    spawn_branch: Option<String>,
    bench: Workbench,
    router: InputRouter,
    painter: Painter,
    /// The terminal's appearance as of the last input this client read.
    ///
    /// Cached rather than asked for at every use, so that there is one place
    /// where a *change* is noticed. The subscription this is fed from
    /// (`CSI ? 2031 h`) means the terminal may answer again hours later, when a
    /// user switches their theme at dusk — and every coloured cell on the
    /// screen is then wrong with no way for the compositor to know, because
    /// nothing in the model changed. See [`Self::note_appearance`].
    appearance: artm_term::Appearance,
    caps: TermCaps,
    screen: Size,
    /// The size last sent to the daemon, so an unchanged layout costs nothing.
    sent: Option<Size>,
    session: Option<SessionId>,
    session_name: String,
    /// The pane set from the last `Attached`, which is where a lease comes from.
    panes: Vec<PaneSummary>,
    /// The window the session itself considers active, from the same snapshot.
    ///
    /// Kept because a layout change has to name one and this client must not
    /// invent it: [`ClientMsg::SetLayout`] carries a [`WindowId`], the daemon
    /// looks it up before it applies anything, and a window id guessed from a
    /// pane's summary would be right only for as long as the client's pane set
    /// happened to be current. `active_window` arrives with every `Attached`,
    /// which is the only authoritative answer there is.
    ///
    /// It is the **session's** window and not this client's — the decision, not
    /// an implementation detail, argued in [`Attachment::action`]'s `tab.*`
    /// arms — which is the other reason the previous value is kept: a change to
    /// it has to be *noticed*, because the client's cursor must move with it or
    /// the sidebar and the daemon disagree about what you are looking at.
    active_window: Option<WindowId>,
    /// The pane the session itself considers focused, from the same snapshot.
    ///
    /// Where the cursor starts when nothing is waiting: attaching to a session
    /// and being shown its own focused pane is what every multiplexer does, and
    /// an empty view would be artm refusing to show you the thing you attached
    /// to.
    session_focus: Option<artm_core::PaneId>,
    /// Whether the attach's first placement of the cursor is still open.
    ///
    /// **artm never moves the view by itself** (the user's decision of
    /// 2026-12-28, recorded in "The panes"). What it does once is *place* the
    /// cursor when a client starts: on the oldest inbox item in the attached
    /// project, or failing that on the session's own focused pane. The agent
    /// listing that says which agents are waiting arrives a round trip after
    /// the attach, so the placement stays open until that answer has landed
    /// and closes for good then — or at once, the moment the user moves the
    /// cursor themselves. After that a newly waiting agent shows in the
    /// sidebar and the inbox count, and the view stays where it is.
    placing: bool,
    /// Whether the next `Attached` should place the cursor on the oldest inbox
    /// item in the project it describes: set when this client attaches to
    /// another project, which is the same initial placement for the project
    /// being opened.
    place_next: bool,
    /// Where `n` and `N` have taken the cursor from, newest last: what `N`
    /// walks back along. See [`Self::jump_awaiting`].
    trail: Vec<RunId>,
    /// Whether the terminal this client draws on has the focus, as the
    /// terminal last reported it (`CSI ? 1004 h`). Assumed until told
    /// otherwise, because a terminal that does not report focus is one
    /// somebody is looking at. Looking at a run only counts while this holds.
    focused: bool,
    /// The shell row the cursor last rested on, which is where an agent you
    /// have just sent a message to steps aside to and where `agent.swap` goes
    /// from an agent. See ADR-0026.
    last_shell: Option<artm_core::PaneId>,
    /// A message this client typed into an agent that reports its own state,
    /// and when: the agent saying it is working within [`STEP_ASIDE_WITHIN`]
    /// is what makes the view step back to the shell.
    submitted: Option<(RunId, Instant)>,
    /// Agents that have reported a state, so whose `Working` can be waited
    /// for. One that never has is stepped away from on the Enter itself.
    reported: std::collections::BTreeSet<RunId>,
    /// `ui.agent_steps_aside`.
    steps_aside: bool,
    /// The last run a control acted on, for a control typed with the cursor
    /// somewhere else.
    ///
    /// The *selected* run is the tree's, not this one: one cursor, one answer.
    /// This is the fallback `run.interrupt` uses when the cursor has moved to a
    /// project and the user plainly means "the agent I was just looking at".
    last_run: Option<RunId>,
    /// An agent in another project that `n` or `N` went to, to put the
    /// cursor on once that project's `Attached` has been adopted.
    ///
    /// The sequencing problem a cross-project jump has: the agent's pane can
    /// only be mirrored once this client is attached to its session, which is
    /// a reply several messages later, so the client remembers where it was
    /// going — the way a split used to remember its new pane — and the
    /// adoption of that session's snapshot lands the cursor and the view on
    /// it.
    ///
    /// The flag says whether landing also focuses the view: `n` and `N` do,
    /// because they are "take me to it"; the cursor walking onto an agent of
    /// another project does not, so `j`/`k` go on moving in the sidebar, and
    /// it lands only if the cursor is still on that agent when the reply
    /// arrives.
    land_on: Option<(SessionId, RunId, bool)>,
    /// The chord in progress, shown so a half-typed binding is visible.
    pending: String,
    /// Which overlay is open, if any.
    ///
    /// **One field, because two overlays must never both be up.** The
    /// which-key panel used to be a `bool` of its own; a second bool per view
    /// would have made "both open" a representable state that every handler
    /// had to remember not to reach, and the painter draws exactly one panel
    /// per frame, so the second one would simply have been invisible rather
    /// than wrong-looking. An `Option` makes the exclusion structural: opening
    /// one is an assignment, which closes whatever was there.
    ///
    /// Three of the five variants hold *which* and nothing else, because their
    /// panels are rebuilt from current state each frame — the keymap and the
    /// mode for which-key, the ring for the log, the roster for the dashboard —
    /// and a cached panel would go on describing the mode you left or stop at
    /// the event you opened it on. The other two hold the only state there is:
    /// what you typed and where the cursor is. Those are laid out every frame
    /// too, from that state. See [`Self::panel`].
    overlay: Option<Overlay>,
    /// The recent events this client kept, for `view.event_log`.
    events: crate::views::EventLog,
    /// How long a half-typed chord may sit before the keys draw themselves.
    ///
    /// `keymap.which_key_delay`, which was configured and read by nothing.
    chord_hint_after: Duration,
    /// Requests sent and not yet answered: resyncs, scroll refreshes,
    /// listings, an `Attach`, and a `CreateSession` whose answer is to be
    /// followed.
    ///
    /// See [`crate::pending`], and [`Attachment::create_session`] for the
    /// follow: the daemon answers with the session it made and does **not**
    /// move this client's attachment, so the client has to ask for that itself
    /// once it knows the id.
    owed: crate::pending::Pending,
    /// The last thing worth saying on the status row, and when it was said.
    ///
    /// **The timestamp is what makes it a message rather than furniture.** This
    /// was a plain `String`, cleared on some paths and overwritten on others
    /// and expired by nothing, so `"bell in pane 4"` from ten minutes ago sat
    /// on the row looking exactly like an answer to the key just pressed. The
    /// user had no way to tell the two apart, and this row is the client's only
    /// channel for *what just happened*.
    ///
    /// Expiry rather than a rendered age: an age (`"4m ago"`) keeps a stale
    /// sentence on screen and merely annotates it, when the sentence had
    /// already stopped being worth the width. It also hands that width back to
    /// [`Attachment::status_line`] most of the time. See [`NOTE_TTL`] and
    /// [`Attachment::expire_note`].
    note: Option<(String, Instant)>,
    /// That the daemon is another build than this client, for as long as this
    /// attachment lasts. See [`Attachment::set_daemon_build`].
    other_build: bool,
    /// What `ui.mouse` says the mouse is for. See [`Attachment::follow_modes`].
    mouse: artm_config::schema::MouseMode,
    /// A local clipboard command, when this machine has one and the session is
    /// not remote. `None` leaves the `OSC 52` to do the job alone.
    ///
    /// Resolved once, at attach, because detection is a `PATH` walk and the
    /// answer cannot change while a client is attached. See
    /// [`artm_term::clipboard::Helper`].
    clipboard: Option<artm_term::clipboard::Helper>,
    /// `[notify]`, which nothing read until this client did.
    ///
    /// See [`Attachment::queue_notification`]. The half served here is the half
    /// that reaches **the terminal the user is in front of** -- the bell and an
    /// escape sequence -- which is the half that works over ssh. `command` and
    /// `coalesce` still need the daemon, because a notification you get when no
    /// client is attached is the whole point of them and this loop is not
    /// running then.
    notify: artm_config::schema::NotifyConfig,
    /// Which sequence to emit, resolved once at startup.
    notify_protocol: artm_term::notify::Protocol,
    /// When the last notification went out, for `notify.min_interval`.
    ///
    /// One clock for the client rather than one per run: the interval exists to
    /// stop a burst of transitions becoming a burst of notifications, and five
    /// runs finishing together is exactly that burst.
    notified_at: Option<Instant>,
    /// Whether the which-key panel has been opened in this attachment.
    ///
    /// What turns [`Priority::Hint`] off. One attachment and not one install:
    /// a user who has just learned the keyboard does not need telling again
    /// this session, and one who attaches next week may well have forgotten.
    help_seen: bool,
    /// Notifications waiting for a backend to write them.
    ///
    /// Queued rather than sent where the transition is noticed, because
    /// [`Self::absorb`] has no backend -- the same shape as
    /// [`Self::copy_request`], flushed in the same place for the same reason.
    pending_notifications: Vec<(String, String, bool)>,
    /// What is selected in the shell pane, by either hand. See [`Marked`].
    marked: Option<Marked>,
    /// Copy mode's cursor, as an absolute line of the pane's transcript.
    ///
    /// `Some` for exactly as long as a mode that reads history is up: it is
    /// placed when copy mode is entered and dropped when it is left, so
    /// "copy mode has a cursor" and "there is a cursor" are one fact rather
    /// than two that can disagree. The *anchor* is the whole design — see
    /// [`crate::mirror`] for the frame it is counted in and [`crate::copy`] for
    /// why a row index would not do.
    copy_cursor: Option<copy::Cursor>,
    /// The last pattern searched for and which way, so `n` and `N` repeat
    /// something rather than naming themselves.
    pattern: Option<(String, Toward)>,
    /// A search walking the history a window at a time. See [`copy::Scan`].
    scan: Option<copy::Scan>,
    /// Text waiting to go on the clipboard.
    ///
    /// A deliberate hop rather than a copy made where the gesture finishes.
    /// Putting text on the clipboard is a write to the terminal, and the
    /// terminal is the backend, which [`Self::dispatch`] does not hold —
    /// `dispatch` is reached from a chord expiring as well as from a read, so
    /// threading a backend through it would thread it through the keymap too.
    /// Instead a settled selection leaves its text here and
    /// [`Self::flush_copy`] performs it later in the same pass, which is also
    /// where the one status line about it is written. The field is the whole
    /// coupling, and it is at most one copy per pass.
    copy_request: Option<String>,
    needs_paint: bool,
    exit: Option<Exit>,
    /// How long the **decoder** may hold a byte that could still be the front
    /// of an escape sequence. Never a chord's deadline: see
    /// [`Self::flush_held_bytes`].
    decoder_timeout: Duration,
    /// When the chord in progress started, so the timeout is measured rather
    /// than approximated by a poll's own deadline. Those are different numbers:
    /// the poll wakes on a tick to re-measure the terminal, and a tick that
    /// fired a half-typed chord would make `<Tab>` unusable on any machine whose
    /// user types slower than [`IDLE_TICK`].
    pending_since: Option<Instant>,
    /// When the sidebar was last repainted to move its ages on.
    ///
    /// An age is a function of the clock, and nothing else in the loop
    /// repaints because time passed: without this, an agent that sat quietly
    /// waiting would read `4s` for as long as nothing else on screen changed.
    /// Once a second is the finest an age is drawn at.
    aged_at: Instant,
    /// When the projects' branches were last read. See
    /// [`crate::spaces::Spaces::refresh_branches`].
    branches_at: Instant,
    /// When this client last asked which worktrees have changes.
    ///
    /// `None` until the first ask, which happens with the other baselines right
    /// after the attach. See [`CHANGES_POLL`].
    changes_polled: Option<Instant>,
    /// When the loop next has to come back for something that is not an
    /// arriving byte. See [`Timer`].
    wake: Timer,
}

impl<D: Duplex> Attachment<D> {
    /// Build the client-side state. Nothing is sent.
    ///
    /// The handshake is the caller's, because what this client offers depends on
    /// what the terminal turned out to be able to do and that is measured where
    /// the terminal is claimed.
    #[must_use]
    pub fn new(
        client: Client<D>,
        loaded: &artm_config::Loaded,
        screen: Size,
        caps: TermCaps,
    ) -> Self {
        Self {
            client,
            mirror: Mirror::new(),
            roster: Roster::new(),
            spaces: Spaces::new(),
            tree: AgentTree::new(),
            harnesses: loaded.config.harness.iter().map(|h| h.name.clone()).collect(),
            taskless: loaded
                .config
                .harness
                .iter()
                .filter(|h| !h.takes_task())
                .map(|h| h.name.clone())
                .collect(),
            spawn_options: SpawnOption::all(&loaded.config.harness),
            presets: loaded.config.preset.clone(),
            last_harness: None,
            spawn_branch: None,
            bench: Workbench::new(),
            router: InputRouter::from_config(loaded),
            painter: Painter::new(screen, caps),
            appearance: artm_term::Appearance::default(),
            caps,
            screen,
            sent: None,
            session: None,
            session_name: String::new(),
            panes: Vec::new(),
            active_window: None,
            session_focus: None,
            land_on: None,
            placing: true,
            place_next: false,
            trail: Vec::new(),
            focused: true,
            last_shell: None,
            submitted: None,
            reported: std::collections::BTreeSet::new(),
            steps_aside: loaded.config.ui.agent_steps_aside,
            last_run: None,
            pending: String::new(),
            overlay: None,
            events: Self::seeded_log(loaded),
            chord_hint_after: Duration::from_millis(loaded.config.keymap.which_key_delay.0),
            owed: crate::pending::Pending::new(),
            note: Self::opening_note(loaded).map(|n| (n, Instant::now())),
            other_build: false,
            mouse: loaded.config.ui.mouse,
            clipboard: match loaded.config.ui.clipboard {
                artm_config::schema::ClipboardMode::Osc52 => None,
                artm_config::schema::ClipboardMode::Auto => artm_term::clipboard::Helper::detect(
                    &loaded.config.ui.clipboard_command,
                    artm_term::clipboard::Place::from_env(),
                ),
            },
            notify_protocol: match loaded.config.notify.protocol {
                artm_config::schema::NotifyProtocol::Detect => {
                    artm_term::notify::Protocol::from_env()
                }
                artm_config::schema::NotifyProtocol::Kitty => artm_term::notify::Protocol::Kitty,
                artm_config::schema::NotifyProtocol::Osc777 => artm_term::notify::Protocol::Osc777,
                artm_config::schema::NotifyProtocol::None => artm_term::notify::Protocol::None,
            },
            notify: loaded.config.notify.clone(),
            notified_at: None,
            help_seen: false,
            pending_notifications: Vec::new(),
            marked: None,
            copy_cursor: None,
            pattern: None,
            scan: None,
            copy_request: None,
            changes_polled: None,
            wake: Timer::default(),
            needs_paint: true,
            exit: None,
            decoder_timeout: Duration::from_millis(loaded.config.keymap.timeout.0),
            pending_since: None,
            aged_at: Instant::now(),
            branches_at: Instant::now(),
        }
    }

    /// The event log this client starts with: the configuration's warnings,
    /// above the stream, as notices.
    ///
    /// **Where a configuration warning finally lands.** `Loaded::warnings` is
    /// assembled with care -- an untrusted project config names the `artm
    /// trust` that would load it, a dangling `defaults.harness` explains why
    /// the agent pane will be empty, an inert key says artm ignores it -- and
    /// until now the whole client read it in exactly one place, `artm config
    /// dump`. A user who typed `artm` saw none of it: their entire project
    /// layer could be ignored with nothing on screen saying so, and the
    /// recovery sentence the trust gate was built around went to a log file or
    /// nowhere.
    ///
    /// The overlay is the right home because it is the one that already means
    /// "things artm wants to tell you", it does not fight the status row for
    /// width, and it keeps them for the whole session rather than until the
    /// next keypress. [`Self::opening_note`] is the pointer to it.
    fn seeded_log(loaded: &artm_config::Loaded) -> crate::views::EventLog {
        let mut log = crate::views::EventLog::new();
        for warning in &loaded.warnings {
            log.notice(warning);
        }
        log
    }

    /// What the status row says on the first frame, or nothing.
    ///
    /// The first warning in full, because the leading one is the most
    /// load-bearing -- `Loader::load` pushes the trust gate's before anything
    /// else -- and because a count on its own ("2 warnings") tells the user
    /// they have a problem without telling them what it is, which is worse than
    /// silence. The rest are counted and the overlay is named.
    ///
    /// The chord comes from the keymap rather than this sentence, for the
    /// reason the which-key panel does: a rebound leader must move it, and a
    /// user who unbound `view.event_log` gets a sentence that stops promising a
    /// key rather than one that names a dead one.
    ///
    /// Cleared by the first prompt or picker, like every other note. That is
    /// the right lifetime for the *pointer*; the warnings themselves are in the
    /// overlay and stay.
    fn opening_note(loaded: &artm_config::Loaded) -> Option<String> {
        let (first, rest) = loaded.warnings.split_first()?;
        let more = if rest.is_empty() { String::new() } else { format!(" (+{} more)", rest.len()) };
        Some(match loaded.keymap.chord_for(artm_config::Mode::Normal, "view.event_log") {
            Some(chord) => format!("{first}{more} — {chord}"),
            None => format!("{first}{more}"),
        })
    }

    /// Say that the daemon is another build than this client, if it is.
    ///
    /// `note` is [`crate::build::mismatch_note`]'s sentence, `None` when the
    /// builds match or either cannot say which it is. It is said three ways,
    /// because a toast alone lasts [`NOTE_TTL`] and the user lost a session the
    /// last time nothing said this: as the opening toast, in full, taking the
    /// place of a configuration warning's pointer; as a notice in the event
    /// log, where it stays; and as a segment on the status row for the whole
    /// attachment, [`crate::build::STATUS_SEGMENT`].
    pub fn set_daemon_build(&mut self, note: Option<String>) {
        let Some(note) = note else { return };
        self.other_build = true;
        self.events.notice(note.clone());
        self.note(note);
    }

    /// Say something as a toast over the view, starting its clock.
    ///
    /// Every refusal, every confirmation and every piece of news in the attach
    /// loop goes through here, which is what gives them one lifetime instead of
    /// each call site's. An empty string clears rather than drawing a bare
    /// separator: several callers compose their text conditionally and
    /// `unwrap_or_default` is the idiom they reach for.
    fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            self.clear_note();
            return;
        }
        self.note = Some((text, Instant::now()));
        self.needs_paint = true;
    }

    /// **Into the sidebar means out of insert mode**, by any route: the
    /// directional focus keys, the pickers and a click.
    ///
    /// The sidebar takes no typing, so insert mode there only turned `j` and
    /// `k` into "the tree pane takes no typing" — `<C-Space> h` landed the user
    /// in a list they could not move through without a second `<C-Space>` per
    /// keystroke. Normal mode is where the sidebar's own keys live; `<CR>` on a
    /// row goes back to insert, as it always has. One function so the keyboard
    /// and the mouse cannot come to disagree about what mode a pane is in,
    /// which is how the click path was first missed.
    fn leave_insert_for_the_sidebar(&mut self) {
        if self.bench.focus() == PaneRole::Tree && self.router.mode() == Mode::Insert {
            self.router.set_mode(Mode::Normal);
        }
    }

    /// **And out of the sidebar means into the view**, the same rule the
    /// other way round.
    ///
    /// Insert mode with the sidebar focused was a dead end: every key was
    /// refused with "takes no typing", and the way out the note named, `l`,
    /// was itself typing in that mode. `<Esc>` from normal mode got you there,
    /// so a key the user presses to back out of something left them stuck.
    /// Asking for insert mode is asking to type, and the view is where typing
    /// goes, already bound to the row the cursor is on — which is what `<CR>`
    /// on that row does too.
    fn insert_means_the_view(&mut self, mode: Mode) {
        if mode == Mode::Insert && self.bench.focus() == PaneRole::Tree {
            self.bench.focus_role(PaneRole::View);
            self.needs_paint = true;
        }
    }

    /// A run as the person reading the screen knows it: its label, the name
    /// the sidebar and the dashboard show.
    ///
    /// Notes and prompt titles used to print the id (`send to run:0`,
    /// `killing run:4`), which appears nowhere else on the attach screen, so
    /// the one line saying what just happened named something the user had to
    /// look up. The id is what is left for a run the roster has not heard of,
    /// which is also what [`RosterEntry::name`](crate::status) falls back to
    /// for a run with no label; `--json` and the logs keep ids throughout.
    fn run_name(&self, run: RunId) -> String {
        self.roster.get(run).map_or_else(|| run.to_string(), |e| e.name().to_owned())
    }

    /// What the row is saying, or `""`.
    ///
    /// The whole of what a reader needs: expiry is `Self::expire_note`'s job
    /// and runs once per pass before the paint, so anything still here is
    /// current by construction and no caller has to ask the clock twice.
    #[must_use]
    pub fn note_text(&self) -> &str {
        self.note.as_ref().map_or("", |(text, _)| text.as_str())
    }

    /// Take the row's message down.
    fn clear_note(&mut self) {
        if self.note.take().is_some() {
            self.needs_paint = true;
        }
    }

    /// Drop a note that has outlived [`NOTE_TTL`], and ask to be woken for one
    /// that has not.
    ///
    /// Called from [`Self::settle_states`], which runs once per pass after the
    /// wake and before the next paint, so an expiry becomes a repaint on the
    /// pass it happens on rather than on the next keystroke.
    fn expire_note(&mut self, now: Instant) {
        let Some((_, at)) = &self.note else { return };
        let deadline = *at + NOTE_TTL;
        if now >= deadline {
            self.note = None;
            self.needs_paint = true;
        } else {
            self.wake.request(deadline);
        }
    }

    /// The client underneath, for the socket options a caller owns.
    ///
    /// Shared, which is enough for `set_read_timeout` and not enough to send
    /// or receive: the loop owns the message sequence, and a caller that read a
    /// frame out from under it would corrupt the stream rather than fail. See
    /// [`LOOP_READ_TIMEOUT`], which is the one use.
    #[must_use]
    pub const fn client(&self) -> &Client<D> {
        &self.client
    }

    #[must_use]
    pub const fn workbench(&self) -> &Workbench {
        &self.bench
    }

    #[must_use]
    pub const fn roster(&self) -> &Roster {
        &self.roster
    }

    #[must_use]
    pub const fn spaces(&self) -> &Spaces {
        &self.spaces
    }

    #[must_use]
    pub const fn tree(&self) -> &AgentTree {
        &self.tree
    }

    /// What the sidebar draws from, borrowed for one frame.
    #[must_use]
    pub fn tree_view(&self) -> crate::tree::View<'_> {
        crate::tree::View {
            spaces: &self.spaces,
            roster: &self.roster,
            panes: &self.panes,
            attached: self.session,
            active_window: self.active_window,
            appearance: self.appearance,
            keys: self.router.keymap(),
            unicode: self.caps.unicode,
            now_ms: Some(crate::cli::epoch_ms()),
        }
    }

    /// The run a control acts on: the cursor's agent, or the last one.
    #[must_use]
    pub fn selected_run(&self) -> Option<RunId> {
        self.tree.selected_agent().or(self.last_run)
    }

    /// Adopt a `ListSessions` reply as the spaces pane's baseline.
    ///
    /// Taken from the caller rather than asked for here, and that is a decision
    /// about the message sequence rather than about tidiness: past the `Attach`
    /// every message from the daemon is unsolicited, so a `ListSessions`
    /// exchange *inside* the attach would block on whatever snapshot happened
    /// to arrive first. `main` lists before it attaches, when a reply is still
    /// the next thing on the socket, and hands the answer over here. Session
    /// events keep it current from then on.
    pub fn set_spaces(&mut self, list: &[artm_proto::SessionSummary]) {
        self.spaces.adopt(list);
        // A session that existed before this client attached has no
        // `SessionCreated` in the stream, so the event log would report its
        // closure by id. See `EventLog::seed_names`.
        self.events.seed_names(list);
        if let Some(session) = self.session {
            self.spaces.set_current(session);
        }
        self.needs_paint = true;
    }

    #[must_use]
    pub const fn mirror(&self) -> &Mirror {
        &self.mirror
    }

    /// The screen as last presented, for a test that wants to read a row.
    #[must_use]
    pub const fn painter(&self) -> &Painter {
        &self.painter
    }

    /// Ask the daemon to attach, and adopt what comes back.
    ///
    /// The size offered is the *shell pane's*, not the terminal's: see the
    /// module doc. A terminal too narrow for readable panes is refused here,
    /// before anything is drawn, because a screen of unusable columns is worse
    /// than a sentence.
    pub fn attach(&mut self, session: Option<SessionId>, passthrough: bool) -> Result<()> {
        let size = self.bench.view_size(self.screen)?;
        let caps = crate::client::caps_from(size, self.caps);
        let reply = self.client.attach(session, caps, passthrough)?;
        self.sent = Some(size);
        self.absorb(&reply)?;
        // The daemon sends `Attached` and then a snapshot per pane in one
        // batch, so the snapshots are usually already in the frame buffer by
        // the time the reply has been decoded. Draining takes them without
        // reading the socket again — which matters because the read timeout is
        // still the reply timeout here, and a blocking read for state that has
        // already arrived would be a ten-second stall in the common case.
        // Anything that did not make it stays for the loop.
        let rest = self.client.drain()?;
        for msg in &rest {
            self.absorb(msg)?;
        }
        if self.session.is_none() {
            return Err(Error::protocol(format!(
                "the daemon answered Attach with {} rather than an attachment",
                crate::cli::daemon_variant(&reply)
            )));
        }
        // Run state arrives as events, and the roster is built from nothing
        // else. `interactive()` adds the pane topic to the monitoring set and
        // no event carries cell data, so the subscription stays cheap.
        self.client.subscribe(artm_proto::Subscription {
            topics: artm_proto::TopicSet::interactive(),
            ..artm_proto::Subscription::default()
        })?;
        self.request_baselines(true)?;
        // A daemon with no agent listing has nothing more to say about what is
        // waiting than it already has.
        if !self.agreed(artm_proto::Features::AGENT_STATE) {
            self.placing = false;
        }
        Ok(())
    }

    /// Ask the daemon which folder each session's shell is in.
    ///
    /// Sent rather than exchanged: past the `Attach` the next message on the
    /// socket is whatever the daemon chose to send, so a client that waited
    /// for this reply would be waiting behind a snapshot. The answer is
    /// absorbed as [`DaemonMsg::SessionPaths`] whenever it arrives, and it is
    /// a whole list, so arriving late or twice changes nothing.
    ///
    /// A daemon that did not negotiate [`artm_proto::Features::SESSION_PATHS`]
    /// is not asked at all — sending an ungated message is a protocol error on
    /// this side, not something to discover from the peer — and the spaces
    /// pane falls back to session names.
    ///
    /// `baseline` is the first call's: every listing goes out. After that only
    /// the listing whose fact is actually missing is asked for, and never while
    /// the same question is still unanswered — an event batch used to send all
    /// four every time any one predicate fired, and again on every batch until
    /// the answers landed. A fact the answer still lacks is recorded as absent
    /// by the model that adopts it, so it is not asked for forever either.
    fn request_baselines(&mut self, baseline: bool) -> Result<()> {
        if self.spaces.wants_counts() && self.owed.ask_listing(Listing::Sessions) {
            self.client.request(&ClientMsg::ListSessions)?;
        }
        if self.agreed(artm_proto::Features::SESSION_PATHS)
            && (baseline || self.spaces.wants_paths())
            && self.owed.ask_listing(Listing::Paths)
        {
            self.client.request(&ClientMsg::ListSessionPaths)?;
        }
        if self.agreed(artm_proto::Features::AGENT_STATE)
            && (baseline || self.roster.wants_inventory())
            && self.owed.ask_listing(Listing::Agents)
        {
            self.client.request(&ClientMsg::ListAgents)?;
        }
        // Beside the agent listing and for the same rows: a run this client
        // learned of from a listing has a state but no note and no age, and
        // an agent that asked its question before you attached would be drawn
        // waiting with nothing to say what for. After `ListAgents`, so the
        // rows it fills in exist by the time it lands.
        if self.agreed(artm_proto::Features::AGENT_NOTES)
            && (baseline || self.roster.wants_notes())
            && self.owed.ask_listing(Listing::Notes)
        {
            self.client.request(&ClientMsg::ListAgentNotes)?;
        }
        // What each agent has spent, for the dashboard: at attach, and after
        // a state change, which is when a harness has sent a new count.
        if self.agreed(artm_proto::Features::AGENT_TOKENS)
            && (baseline || self.roster.wants_tokens())
            && self.owed.ask_listing(Listing::Tokens)
        {
            self.roster.tokens_asked();
            self.client.request(&ClientMsg::ListAgentTokens)?;
        }
        // The worktree inventory, which this loop did not ask for at all until
        // now — and the row that says **where an agent's work is** cannot be
        // drawn without it. `RosterEntry::worktree` is only an id; the branch
        // and the path are on `WorktreeSummary` and nowhere else.
        //
        // A baseline rather than a repair, for the reason
        // [`crate::status::Roster::wants_worktrees`] gives. Gated on
        // `WORKTREE_ADMIN`, because sending an ungated message is a protocol
        // error on this side rather than something to discover from the peer,
        // and a daemon that withholds the bit leaves every row's second line
        // undrawn — which is exactly what it is.
        if self.agreed(artm_proto::Features::WORKTREE_ADMIN)
            && self.roster.wants_worktrees()
            && self.owed.ask_listing(Listing::Worktrees)
        {
            self.client.request(&ClientMsg::ListWorktrees)?;
        }
        self.poll_changes()?;
        Ok(())
    }

    /// Ask which worktrees have changes in them, at most every
    /// [`CHANGES_POLL`].
    ///
    /// The one thing this client asks for on a clock. Everything else it knows
    /// arrives because something happened — a pty wrote, a run changed state,
    /// a session was created — and a working tree changing is the one fact in
    /// the product that nothing anywhere can push. The debounce is here rather
    /// than at the call sites so that calling it from the baselines, from a
    /// tick and from an event batch all cost the same: nothing, until it is
    /// time.
    ///
    /// A daemon that did not negotiate the bit is never asked at all — sending
    /// an ungated message is a protocol error on this side — and every worktree
    /// then stays unknown and draws nothing, which is exactly what it is.
    fn poll_changes(&mut self) -> Result<()> {
        if !self.agreed(artm_proto::Features::WORKTREE_CHANGES) {
            return Ok(());
        }
        if self.changes_polled.is_some_and(|at| at.elapsed() < CHANGES_POLL) {
            return Ok(());
        }
        self.changes_polled = Some(Instant::now());
        self.client.request(&ClientMsg::ListWorktreeChanges)
    }

    /// Whether a feature was negotiated with this daemon.
    fn agreed(&self, feature: artm_proto::Features) -> bool {
        self.client.negotiated().is_some_and(|n| n.features.contains(feature))
    }

    /// Drive the loop until something ends it.
    pub fn run<R: Driver, B: RenderBackend>(
        &mut self,
        driver: &mut R,
        backend: &mut B,
    ) -> Result<Exit> {
        loop {
            if let Some(exit) = self.step(driver, backend)? {
                return Ok(exit);
            }
        }
    }

    /// One pass: draw what changed, wait, absorb what woke us.
    ///
    /// Public, and the reason is a test rather than a feature. A caller that
    /// wants to assert "the shell's output reached the screen" has to be able to
    /// advance the loop and look, and the only alternative — a `run` that stops
    /// on a timer — would make the assertion depend on how fast the machine
    /// running it is. `crates/artmd/tests/socket.rs` steps this against the real
    /// daemon.
    ///
    /// `Ok(None)` means the attachment is still live.
    pub fn step<R: Driver, B: RenderBackend>(
        &mut self,
        driver: &mut R,
        backend: &mut B,
    ) -> Result<Option<Exit>> {
        self.paint(backend)?;
        if let Some(exit) = self.exit {
            return Ok(Some(exit));
        }
        let wake = driver.wait(self.tick())?;
        if wake.wire {
            self.absorb_wire()?;
        }
        // Only while the attachment is still live: a hangup noticed above means
        // the socket is gone, and a detach written to it would fail with a
        // broken pipe where the loop has an orderly answer already.
        if wake.input && self.exit.is_none() {
            self.absorb_input(driver)?;
        }
        self.flush_held_bytes()?;
        self.raise_chord_hint();
        // After absorbing and before the next paint: a held transition becomes
        // the roster's own state here, and the row is then composed from the
        // roster like every other row. Nothing is replayed from a queue.
        self.settle_states();
        // Once per pass, debounced: the loop wakes on input, on the wire and on
        // the idle tick, and none of those is a clock. Putting the ask here
        // rather than on a timer of its own means a client whose terminal is
        // busy polls no more often than one that is idle, and a detached client
        // polls not at all because this loop is not running.
        if self.exit.is_none() {
            self.poll_changes()?;
        }
        self.flush_copy(backend)?;
        self.flush_notifications(backend)?;
        self.follow_modes(backend)?;
        self.check_size(driver, backend)?;
        Ok(self.exit)
    }

    /// How long to wait.
    ///
    /// Bytes the decoder is holding shorten the wait so their deadline is
    /// noticed near when it passes; it does not *set* the wait, because the
    /// deadline is measured against a clock rather than against whichever poll
    /// happened to expire. A half-typed **chord** does not shorten it: a chord
    /// has no deadline (see [`Self::flush_held_bytes`]), and keying this on
    /// [`InputRouter::is_pending`] woke the loop every `keymap.timeout` for as
    /// long as somebody sat with the leader pressed.
    ///
    /// [`IDLE_TICK`] is the ceiling and the [`Timer`] can only bring it in,
    /// which is what makes a damped transition land near its own deadline
    /// however busy the socket is.
    fn tick(&self) -> Duration {
        let ceiling = if self.router.holds_bytes() {
            IDLE_TICK.min(self.decoder_timeout.max(Duration::from_millis(1)))
        } else {
            IDLE_TICK
        };
        self.wake.wait(Instant::now(), ceiling)
    }

    /// Publish anything the damping rule has finished holding.
    ///
    /// Called once per pass, before the next paint. The deadline is re-asked
    /// of the roster rather than remembered here, so a transition that was
    /// overtaken by a fresher one takes its deadline with it.
    fn settle_states(&mut self) {
        let now = Instant::now();
        if self.roster.settle(now) {
            self.needs_paint = true;
            // The counts on the status row and on the project rows are a
            // function of state, so a publish moves them.
            if let Some(session) = self.session {
                self.spaces.set_states(session, self.roster.state_counts());
            }
        }
        self.wake.clear();
        if let Some(at) = self.roster.next_deadline() {
            self.wake.request(at);
        }
        // After the clear, for the same reason the roster's deadline is after
        // it: this is the one place the loop decides when it next wants waking,
        // and a note that had asked earlier would have its request dropped here.
        self.expire_note(now);
        // The idle tick wakes this loop ten times a second anyway, so moving
        // the ages on is a repaint at most once a second, and only while a
        // row has an age to draw. The painter's diff sends only the cells
        // whose text changed.
        if now.duration_since(self.aged_at) >= Duration::from_secs(1)
            && self.roster.entries().any(|e| e.since_ms.is_some())
        {
            self.aged_at = now;
            self.needs_paint = true;
        }
        // Every few seconds, because a checkout in a project's shell tells
        // nobody: a few small file reads, and a repaint only if one moved.
        if now.duration_since(self.branches_at) >= Duration::from_secs(3) {
            self.branches_at = now;
            if self.spaces.refresh_branches() {
                self.needs_paint = true;
            }
        }
    }

    /// Release a byte the decoder is holding, and **never** a chord.
    ///
    /// Two things used to share one clock and only one of them should have had
    /// it. A lone `<Esc>` *byte* cannot be told from the front of an escape
    /// sequence without waiting, so the decoder waits: that is a fact about
    /// bytes and it keeps `keymap.timeout`. A half-typed **chord** is a fact
    /// about intent, and discarding one on a timer meant that pressing the
    /// leader and then thinking — or reading the which-key panel that the
    /// leader had just raised — threw the chord away underneath the reader.
    ///
    /// So a chord now waits indefinitely. It ends when a key completes it,
    /// when a key cannot continue it, or when `<Esc>` abandons it, and
    /// [`InputRouter::flush_timeout`] no longer touches `pending`.
    ///
    /// `pending_since` survives because [`Self::raise_chord_hint`] still wants
    /// to know how long the chord has been waiting — it raises the panel and
    /// then leaves it up, which is the behaviour this change was needed for.
    fn flush_held_bytes(&mut self) -> Result<()> {
        if !self.router.is_pending() {
            self.pending_since = None;
            return Ok(());
        }
        let started = *self.pending_since.get_or_insert_with(Instant::now);
        if started.elapsed() < self.decoder_timeout {
            return Ok(());
        }
        self.router.set_focus(self.bench.focus().focus());
        self.router.set_dismissable(self.reading_panel_up());
        for d in self.router.flush_timeout() {
            self.dispatch(d)?;
        }
        Ok(())
    }

    /// Draw the keys on their own once a chord has been half-typed for a while.
    ///
    /// `keymap.which_key_delay` was configured and read by nothing: the panel
    /// could only be asked for with `<C-Space> ?`, which is no use to the person
    /// who does not yet know what is under the leader. This is the other half,
    /// and it is a wiring rather than a rewrite — [`crate::help::menu`] and
    /// [`crate::help::Panel::place`] take an arbitrary prefix, and
    /// [`Self::panel`] already draws the pending one.
    ///
    /// Keyed on the router's **pending keys** rather than on
    /// [`InputRouter::is_pending`], which is also true while the decoder is
    /// holding the front of an escape sequence: a lone `<Esc>` is exactly that,
    /// so the panel would otherwise appear 400 ms after every press of it and
    /// vanish when the chord timeout released it.
    ///
    /// It never *replaces* an overlay. A prompt that lost the keyboard to a
    /// panel appearing over it would be the worst kind of surprise, and the
    /// chord that opened the prompt resolved before it opened.
    fn raise_chord_hint(&mut self) {
        if self.overlay.is_some()
            || (self.router.pending_keys().is_empty() && !self.router.in_oneshot())
        {
            return;
        }
        let Some(since) = self.pending_since else { return };
        if since.elapsed() < self.chord_hint_after {
            return;
        }
        self.overlay = Some(Overlay::WhichKey);
        self.needs_paint = true;
    }

    /// Read the socket once and absorb everything that became complete.
    fn absorb_wire(&mut self) -> Result<()> {
        for msg in self.client.pump()? {
            self.absorb(&msg)?;
        }
        if self.client.connection().hung_up() {
            self.exit = Some(Exit::DaemonStopped);
        }
        Ok(())
    }

    /// One daemon message.
    ///
    /// The mirror gets first refusal on every message, because it is the one
    /// that knows which of them are about grid content, and it answers `None`
    /// for the rest.
    fn absorb(&mut self, msg: &DaemonMsg) -> Result<()> {
        // Before the mirror sees it: an `Attached` for a session nobody asked
        // for must not be mirrored either, and the answer to a followed
        // `CreateSession` is followed rather than adopted -- the daemon is
        // still streaming the old session until the `Attach` it prompts is
        // answered, and that answer is what gets adopted.
        if let DaemonMsg::Attached { session, .. } = msg {
            let id = session.summary.id;
            match self.owed.attached(id, self.session) {
                crate::pending::AttachedIs::Adopt => {}
                crate::pending::AttachedIs::Follow => return self.send_attach(id),
                crate::pending::AttachedIs::Ignore => {
                    tracing::debug!(session = %id, "ignored an Attached for a session not asked for");
                    return Ok(());
                }
            }
            self.owed.reattached();
        }
        if let DaemonMsg::Snapshot { pane, grid } = msg {
            self.owed.snapshot_arrived(*pane, grid.region.top >= 0);
        }
        if let Some(verdicts) = self.mirror.handle(msg)? {
            if !verdicts.is_empty() {
                self.needs_paint = true;
            }
            // A **mouse** selection is of what is on the screen, and the screen
            // under it just moved. It is anchored to screen cells, so there is
            // nothing to hold it still as the content scrolls out from under
            // it, and a highlight left in place would mark cells that no
            // longer hold the text it was made of — which is worse than losing
            // it. Whatever was already sent to the clipboard stays there; this
            // drops the highlight, not the copy.
            //
            // A **keyboard** selection is not dropped, and that difference is
            // the point of copy mode: its ends are absolute lines, so the pane
            // printing underneath moves the rows and not the selection. The
            // two cases are told apart here rather than at the gesture because
            // this is the only place that knows the content moved.
            if let Some(shown) = self.bench.view_pane()
                && verdicts.iter().any(|(pane, _)| *pane == shown)
                && matches!(self.marked, Some(Marked::Mouse(_)))
            {
                self.marked = None;
                self.needs_paint = true;
            }
            if verdicts.iter().any(|(_, a)| a.needs_resync()) {
                // Expected traffic, not corruption: the daemon drops deltas on
                // purpose under backpressure, and the only correct answer is to
                // ask for authoritative state.
                // Once per pane until its snapshot arrives: asking again on
                // every message is load exactly when the daemon is shedding it.
                for req in self.mirror.resync_requests() {
                    if let ClientMsg::RequestSnapshot { pane, .. } = &req
                        && !self.owed.ask_resync(*pane)
                    {
                        continue;
                    }
                    self.client.request(&req)?;
                }
            }
            self.refresh_scrolled()?;
            // A window arrived, so a search in flight has something new to
            // look at. Driven from here because a scan is one bounded request
            // per answer: the rows it wants next are not knowable until the
            // rows it asked for are in.
            if matches!(msg, DaemonMsg::Snapshot { .. }) {
                if self.scan.is_some() {
                    self.advance_scan()?;
                } else {
                    // Not while a scan is walking: those windows are being read
                    // rather than looked at, and a cursor dragged into each one
                    // would end the search somewhere nobody asked to be.
                    self.pin_cursor();
                }
            }
        }
        match msg {
            // Already vetted at the top: this is the session shown, the first
            // one, or the answer to an `Attach` this client sent.
            DaemonMsg::Attached { session, .. } => self.adopt(session),
            // The fence ahead of a `CreateSession`. See [`crate::pending`].
            DaemonMsg::Pong { token } => self.owed.pong(*token),
            // A listing asked for mid-loop, to fill in what an event could not
            // carry. Merged rather than adopted: see `Spaces::merge`.
            DaemonMsg::SessionList(list) => {
                self.owed.listing_answered(Listing::Sessions);
                self.spaces.merge(list);
                self.needs_paint = true;
            }
            DaemonMsg::SessionPaths(paths) => {
                self.owed.listing_answered(Listing::Paths);
                self.spaces.adopt_paths(paths);
                self.needs_paint = true;
            }
            DaemonMsg::AgentList(agents) => {
                self.owed.listing_answered(Listing::Agents);
                self.roster.adopt_agents(agents);
                // The daemon keeps an ended run's record after its pane is
                // closed, so a listing names runs this client already dropped
                // when the pane went. In the attached session the snapshot
                // says which panes exist, and an ended run with none is not
                // brought back as a row that leads nowhere.
                if let Some(session) = self.session {
                    let ids: Vec<artm_core::PaneId> = self.panes.iter().map(|p| p.id).collect();
                    self.roster.forget_ended_gone(session, &ids);
                }
                self.place();
                self.follow_selection();
                // Without `AgentNotes` this listing is the last word on what
                // is waiting, so the first placement has had it.
                if !self.agreed(artm_proto::Features::AGENT_NOTES) {
                    self.placing = false;
                }
                self.needs_paint = true;
            }
            DaemonMsg::AgentNotes(notes) => {
                self.owed.listing_answered(Listing::Notes);
                self.roster.adopt_notes(notes);
                // The notes are what order the inbox for runs that were
                // already waiting, so the placement is made now and closed.
                if self.placing {
                    self.place();
                    self.follow_selection();
                    self.placing = false;
                }
                self.needs_paint = true;
            }
            DaemonMsg::AgentTokens(tokens) => {
                self.owed.listing_answered(Listing::Tokens);
                self.roster.adopt_tokens(tokens);
                self.needs_paint = true;
            }
            // The inventory. A whole answer, so it replaces rather than
            // merges; no cursor movement, for the same reason an arriving
            // `WorktreeChanges` moves none.
            DaemonMsg::WorktreeList { worktrees, .. } => {
                self.owed.listing_answered(Listing::Worktrees);
                self.roster.adopt_worktrees(worktrees);
                self.needs_paint = true;
            }
            DaemonMsg::WorktreeChanges(changes) => {
                // A whole answer, so it replaces rather than merges, and a
                // repaint because a `±` may have appeared or gone. No cursor
                // movement: `}` moves the cursor and an arriving poll must
                // not, or the sidebar would wander while somebody reads it.
                self.roster.adopt_changes(changes);
                self.needs_paint = true;
            }
            DaemonMsg::Events(events) => {
                // One at a time rather than `Roster::apply_all`, because the
                // log's line for an event must name the state *that* event
                // produced: fold a batch first and every line in it would
                // report the state the last one left.
                for ev in events {
                    if let Payload::Run(RunEvent::StateChanged { run, to, .. }) = &ev.payload {
                        self.reported.insert(*run);
                        let asked = self
                            .submitted
                            .is_some_and(|(r, at)| r == *run && at.elapsed() <= STEP_ASIDE_WITHIN);
                        if asked
                            && *to == TaskState::Working
                            && self.tree.selected_agent() == Some(*run)
                        {
                            self.step_aside(*run);
                        }
                    }
                    self.roster.apply(ev);
                    self.events.absorb(ev, &self.roster);
                    // After the fold, so the notification reports the state the
                    // roster now holds rather than the one it is leaving.
                    self.queue_notification(ev);
                    // An agent the daemon lost is a dead end on screen unless
                    // something says the conversation can be carried on.
                    if let Payload::Run(RunEvent::Orphaned { run }) = &ev.payload {
                        self.note(format!(
                            "an agent was orphaned by a daemon restart; {}",
                            crate::dash::orphan_remedy(*run)
                        ));
                    }
                }
                self.spaces.apply_all(events);
                // A project or an agent that turned up while attached is
                // missing the facts only a listing carries — the folder, the
                // session a run is in, what is hosting it. Asking again is a
                // bare tag on the wire and an answer the loop absorbs whenever
                // it turns up, so there is nothing to block on.
                self.attribute_local_runs();
                if self.spaces.wants_paths()
                    || self.spaces.wants_counts()
                    || self.roster.wants_inventory()
                    || self.roster.wants_worktrees()
                    || self.roster.wants_tokens()
                {
                    self.request_baselines(false)?;
                }
                // The session this client is in is the one session whose run
                // counts it can keep live: a run event names a run and not a
                // session, so every other line's counts stay as the listing
                // left them. See `Spaces::set_states`.
                if let Some(session) = self.session {
                    self.spaces.set_states(session, self.roster.state_counts());
                }
                self.follow_selection();
                self.needs_paint = true;
            }
            DaemonMsg::PaneExit { pane, code, signal } => {
                self.note(match (code, signal) {
                    (Some(c), _) => format!("pane {pane} exited ({c})"),
                    (None, Some(s)) => format!("pane {pane} was signalled ({s})"),
                    (None, None) => format!("pane {pane} exited"),
                });
                // Recorded on the summary too, not just said once. The daemon
                // refuses input for a pane with no child, and the only other
                // place this client learns that a pane has died is the next
                // `Attached` — which a session that is no longer being resized
                // may never send. Without this, every keystroke after the
                // shell exits relays the same `InvalidRequest` and the user is
                // told what the daemon refused rather than what has happened.
                if let Some(s) = self.panes.iter_mut().find(|s| s.id == *pane) {
                    s.exited = Some(code.unwrap_or(0));
                }
                self.needs_paint = true;
            }
            DaemonMsg::PaneTitle { .. } => self.needs_paint = true,
            DaemonMsg::PaneBell { pane } => {
                self.note(format!("bell in pane {pane}"));
                self.needs_paint = true;
            }
            DaemonMsg::Detached => self.exit = Some(Exit::Detached),
            // The same end of the same attachment, with the daemon's reason on
            // it. A client that negotiated `DETACH_REASON` gets this instead of
            // `Detached`, never as well as it.
            DaemonMsg::DetachedBecause { reason } => {
                self.exit = Some(match *reason {
                    artm_proto::DetachReason::LastPaneExited { pane, code, .. } => {
                        Exit::LastPaneExited { pane, code }
                    }
                    artm_proto::DetachReason::SessionKilled => Exit::SessionKilled,
                });
            }
            // A refusal is not the end of an attachment. The daemon says no to
            // plenty of things a key can ask for — a scroll it cannot serve, a
            // run that has gone — and dropping the session over one would lose
            // the screen the user came to read.
            DaemonMsg::Error { code, text } => {
                self.note(format!("{text} ({code:?})"));
                // A session that was not made is not one to follow -- but only
                // the error that answers the `CreateSession` says so. One that
                // answers an older request arrives before the fence's `Pong`
                // and leaves the follow armed. See [`crate::pending`].
                self.owed.error_arrived();
                self.needs_paint = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// Adopt the layout an `Attached` describes.
    ///
    /// Sent unsolicited after every rebuild, and the daemon follows it with a
    /// snapshot per pane, so there is nothing to request here. The shell
    /// binding is *kept* if the pane it names survived the rebuild: a resize
    /// must not throw the user back to the session's focused pane when they
    /// had jumped somewhere else.
    fn adopt(&mut self, snap: &SessionSnapshot) {
        // **A pane whose shell exited, gone from the layout that follows.** The
        // daemon closes a plain shell's pane when the shell exits
        // (`close_if_shell`), and the only thing it says first is `PaneExit` —
        // a transient note about a death, not about a split disappearing from
        // under the user. The wire has no note for it and does not need one:
        // this client recorded the exit, and it can see the pane is not in the
        // new layout.
        let closed: Vec<artm_core::PaneId> = if Some(snap.summary.id) == self.session {
            self.panes
                .iter()
                .filter(|p| p.exited.is_some() && !snap.panes.iter().any(|q| q.id == p.id))
                .map(|p| p.id)
                .collect()
        } else {
            Vec::new()
        };
        // A shell row the cursor is on that has just become an agent's — its
        // shell ran `claude` — keeps the cursor: the user is looking at the
        // agent they started, and it is a different kind of row now.
        let became_agent = match self.tree.cursor() {
            Some(crate::tree::Node::Terminal(p)) => {
                snap.panes.iter().find(|q| q.id == p).and_then(|q| q.run.map(|r| (r, p)))
            }
            _ => None,
        };
        let was_on_agent = self.tree.selected_agent();
        self.session = Some(snap.summary.id);
        self.session_name = snap.summary.name.clone();
        self.spaces.set_current(snap.summary.id);
        self.panes = snap.panes.clone();
        for q in &snap.panes {
            if let Some(run) = q.run {
                self.roster.ensure(run, q.id, snap.summary.id);
            }
        }
        let ids: Vec<artm_core::PaneId> = snap.panes.iter().map(|q| q.id).collect();
        let forgotten = self.roster.forget_gone(snap.summary.id, &ids);
        if let Some((run, _)) = became_agent {
            self.tree.select_agent(run);
        }
        match closed.as_slice() {
            [] => {}
            [pane] => self.note(format!("pane {pane} closed with its shell")),
            many => self.note(format!("{} panes closed with their shells", many.len())),
        }
        let moved = self.active_window.is_some_and(|w| w != snap.active_window);
        self.active_window = Some(snap.active_window);
        self.session_focus = Some(snap.focus);
        self.attribute_local_runs();
        let mut tree = std::mem::take(&mut self.tree);
        tree.reconcile(&self.tree_view());
        self.tree = tree;
        let session = snap.summary.id;
        let landing = self.land_on.filter(|(s, ..)| *s == session).and_then(|(_, run, focus)| {
            (focus || self.tree.selected_agent() == Some(run)).then_some((run, focus))
        });
        if self.land_on.is_some_and(|(s, ..)| s == session) {
            self.land_on = None;
        }
        let place = std::mem::take(&mut self.place_next);
        let first_waiting = self.roster.inbox_in(session).first().copied();
        // `n` or `N` went to an agent in this project before it was the
        // attached one: now its pane can be mirrored, so that is where the
        // cursor and the view go.
        if let Some((run, focus)) = landing {
            self.placing = false;
            self.tree.select_agent(run);
            if focus {
                self.bench.focus_role(PaneRole::View);
            }
        } else if place && let Some(run) = first_waiting {
            // Attaching to a project opens on the oldest thing in it that
            // needs you. A placement, once, as the project is opened — not a
            // claim: nothing after this moves the cursor but the user.
            self.tree.select_agent(run);
        } else if self.tree.cursor().is_none()
            && was_on_agent.is_some_and(|run| forgotten.contains(&run))
        {
            // The agent you were looking at has exited and its row has gone:
            // back to the shell, rather than an empty view.
            self.step_to_shell(snap.focus);
        } else if moved {
            // The tab changed, so the cursor goes to the new window's focused
            // pane whatever it was on before. It is not a preference: the sidebar's
            // cursor decides what the view shows, the daemon sizes only the
            // active window's panes, and a cursor left on a pane in the window
            // we have just left would leave the client drawing a grid at a
            // geometry the daemon is no longer maintaining — the two would
            // disagree about what you are looking at. It fires for a tab
            // *this* client did not switch, too, which is the cost of the
            // active window being the session's and is the same cost the
            // session's focus and zoom already carry.
            //
            // After the reconcile, not before: the pane comes from the snapshot
            // being adopted, so it is current by construction, and a cursor set
            // first would be dropped by a reconcile against a sidebar whose
            // project list has not arrived yet.
            self.select_pane(snap.focus);
        }
        self.place();
        self.follow_selection();
        self.needs_paint = true;
    }

    /// Say which project an agent is in when the client can see that it is
    /// this one.
    ///
    /// Not a guess: `self.panes` is the attached session's pane set from its
    /// own snapshot, so a run whose pane is in it *is* a run in this session.
    /// The inventory is still asked for — it is the only thing that can
    /// attribute an agent somewhere else — but an agent in front of you does
    /// not have to wait a round trip to be drawn under its own project.
    fn attribute_local_runs(&mut self) {
        let Some(session) = self.session else { return };
        let ours: Vec<artm_core::PaneId> = self.panes.iter().map(|p| p.id).collect();
        self.roster.attribute(session, &ours);
    }

    /// Put the cursor on one pane of this session, by whichever row it is.
    ///
    /// A pane holding an agent is an `Agent` row and a plain one a `Terminal`
    /// row, and selecting the wrong kind would leave the cursor on a row that
    /// is not drawn. The first placement closes afterwards, because the cursor has
    /// been put somewhere on purpose.
    fn select_pane(&mut self, pane: artm_core::PaneId) {
        self.placing = false;
        match self.roster.entries().find(|e| e.pane == pane).map(|e| e.run) {
            Some(run) => self.tree.select_agent(run),
            None => self.tree.select(crate::tree::Node::Terminal(pane)),
        }
    }

    /// The attach's first placement of the cursor, while it is open.
    ///
    /// The oldest thing in this project that needs you, first — and failing
    /// that, the pane the session itself has focused, so an attach shows you
    /// the thing you attached to rather than an empty column. Called where
    /// the facts it needs arrive (the snapshot, the agent listing, the notes)
    /// and **never from the event stream**: an agent that starts waiting is
    /// an event, and an event must not move the cursor. See
    /// [`Self::placing`].
    fn place(&mut self) {
        if self.placing {
            if let Some(run) = self.session.and_then(|s| self.roster.inbox_in(s).first().copied()) {
                self.tree.select_agent(run);
            } else if self.tree.cursor().is_none()
                && let Some(pane) = self.session_focus
            {
                match self.roster.entries().find(|e| e.pane == pane).map(|e| e.run) {
                    Some(run) => self.tree.select_agent(run),
                    None => self.tree.select(crate::tree::Node::Terminal(pane)),
                }
            }
        }
    }

    /// Point the view at whatever the sidebar's cursor is on.
    ///
    /// Never moves the cursor itself: see [`Self::place`] for the one time
    /// artm does.
    fn follow_selection(&mut self) {
        if let Some(run) = self.tree.selected_agent() {
            self.last_run = Some(run);
        }
        if let Some(crate::tree::Node::Terminal(pane)) = self.tree.cursor() {
            self.last_shell = Some(pane);
        }
        let bound = self.tree.selected_pane(&self.tree_view());
        match bound {
            // Only a pane of the session this client is attached to can be
            // mirrored: the daemon resolves a `PaneId` through the attachment
            // and sends frames for nothing else. A cursor elsewhere is a view
            // that says so, not a pane bound hopefully.
            Some((session, pane)) if Some(session) == self.session => self.bench.bind_view(pane),
            _ => self.bench.unbind_view(),
        }
        self.derive_lease();
    }

    /// What this client believes about who holds the pane it is showing.
    ///
    /// Derived from facts or left `Unknown`; never inferred from screen
    /// contents. A lease this client already took is kept, so typing does not
    /// hand the pane back on the next rebuild.
    fn derive_lease(&mut self) {
        let derived = self.derive_view_lease();
        let keep_mine = self.bench.lease() == LeaseView::Mine && derived == LeaseView::Nobody;
        if !keep_mine {
            self.bench.set_lease(derived);
        }
    }

    /// The view's lease, from two facts and no guesses.
    ///
    /// **Every agent is a child process in a pane's pty**, so every live pane
    /// takes typing: a chat harness reads its terminal, and answering one *is*
    /// typing into its view. That is what collapsed this function. It used to
    /// have a third case — an agent the daemon drove, rendering into a pane
    /// with no pty, which could never be typed into and whose question needed a
    /// turn protocol nobody had designed — and that kind of agent stopped
    /// existing when the loop became a process of its own
    /// ([ADR-0038](../../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
    ///
    /// What is left:
    ///
    /// - A pane this client cannot see, or one whose child has exited, is
    ///   [`LeaseView::Unknown`] — a refusal, because artm will not type blind.
    /// - A live pane is typeable. [`LeaseView::Blocked`] when the agent in it
    ///   has *certainly* asked something, which is only a louder way of saying
    ///   the same thing: `could_claim` includes it, so a keystroke claims the
    ///   lease and goes through.
    ///
    /// An *uncertainly* waiting agent gets no special treatment, deliberately:
    /// the whole argument of [`crate::status`] is that a maybe must not be
    /// acted on as a certainty.
    fn derive_view_lease(&self) -> LeaseView {
        let Some(pane) = self.bench.view_pane() else { return LeaseView::Unknown };
        let Some(summary) = self.panes.iter().find(|s| s.id == pane) else {
            return LeaseView::Unknown;
        };
        if summary.exited.is_some() {
            return LeaseView::Unknown;
        }
        match self.roster.entries().find(|e| e.pane == pane) {
            Some(e) if e.is_certainly_waiting() => LeaseView::Blocked,
            _ => LeaseView::Nobody,
        }
    }

    /// Read the terminal once and route what it said.
    fn absorb_input<R: Driver>(&mut self, driver: &mut R) -> Result<()> {
        let mut buf = [0u8; INPUT_CHUNK];
        let n = match driver.read_input(&mut buf) {
            Ok(n) => n,
            // Nothing read, which is not the same as the end of input: a
            // signal landed mid-read or the poll's readiness was spurious.
            // The next wake reads again.
            Err(e) if e.is_would_block() => return Ok(()),
            Err(e) => return Err(e),
        };
        if n == 0 {
            // The terminal is gone. Detaching is the honest response: the runs
            // are the daemon's and must outlive this client.
            //
            // Best effort, and deliberately not `?`. A terminal that vanished
            // is often a connection that vanished with it, and the daemon is
            // specified to find a client crash indistinguishable from a clean
            // detach — so a courtesy message that cannot be written changes
            // nothing about what happens next, and reporting it as the reason
            // the client exited would name the wrong thing.
            if let Err(e) = self.client.request(&ClientMsg::Detach) {
                tracing::debug!(error = %e, "the detach could not be sent; the socket is gone");
            }
            self.exit = Some(Exit::Detached);
            return Ok(());
        }
        // Where the focus is decides which bindings are live, so it is pushed
        // into the router **before** the bytes are read rather than after a
        // focus move: a `when` clause evaluated against last frame's focus
        // would be a key that worked one keystroke late. One assignment per
        // read, which is cheaper than noticing every path that moves the focus
        // — `h`, `l`, a click, `<C-Space> n`, an attach — and impossible to
        // forget from one of them.
        self.router.set_focus(self.bench.focus().focus());
        // The same reasoning, for the panel that only reads: the router has
        // to know it is up before it sees the `<Esc>` that closes it.
        self.router.set_dismissable(self.reading_panel_up());
        for d in self.router.feed(&buf[..n]) {
            self.dispatch(d)?;
        }
        // After the dispatches rather than inside them: an appearance report is
        // not a `Dispatch` — the router records it and forwards nothing — so
        // this is the one point where the answer can have changed.
        self.note_appearance();
        Ok(())
    }

    /// Adopt a new answer about the terminal's appearance, and repaint if it
    /// is new.
    ///
    /// **The invalidate is the whole point.** `crate::status::RowStatus::colour`
    /// is a function of the appearance, so a second report changes the colour
    /// of cells whose *glyphs* are identical — and the compositor diffs against
    /// what it believes is on the screen, which for every unchanged row is the
    /// old colour it already wrote. A plain `needs_paint` would compose the
    /// same frame, diff it against a front buffer holding the new colours, and
    /// find nothing to send; the screen would keep the old palette until
    /// something else happened to touch each row. `invalidate` is the honest
    /// answer for the same reason a reattach uses it: artm no longer knows what
    /// is on the screen.
    ///
    /// Guarded on a *change*, because the probe is asked once per attach and
    /// the fallback and the report routinely arrive a millisecond apart — an
    /// unconditional invalidate would be a full repaint on every keystroke that
    /// shared a read with them.
    fn note_appearance(&mut self) {
        let now = self.router.appearance();
        if now == self.appearance {
            return;
        }
        tracing::debug!(from = %self.appearance, to = %now, "the terminal's appearance changed");
        self.appearance = now;
        // The frames' colours are a function of the appearance too, so the
        // painter learns it before the repaint draws them.
        self.painter.set_appearance(now);
        self.painter.invalidate();
        self.needs_paint = true;
    }

    /// Whether a panel that only reads is on the screen: one up, and not one
    /// that takes the keyboard.
    fn reading_panel_up(&self) -> bool {
        self.overlay.as_ref().is_some_and(|o| !o.captures())
    }

    /// One routed input event.
    fn dispatch(&mut self, d: Dispatch) -> Result<()> {
        // An overlay that has the keyboard gets everything, and the pane gets
        // nothing — including the keys the passthrough list would normally give
        // it. See [`crate::prompt`] for why that is correct and why it cannot
        // strand anybody.
        if self.overlay.as_ref().is_some_and(Overlay::captures) {
            return self.overlay_input(d);
        }
        // The which-key panel is dismissed by the next thing you do, and the
        // key that dismissed it still does whatever it does. That is the
        // cheaper of the two rules: a panel that swallowed one keystroke would
        // make `<C-Space> ?` cost a key to close, and a panel closed only by a
        // dedicated key would be a mode.
        //
        // Three things are not "the next thing you did". An action closes it
        // in [`Self::action`] instead, which is what lets `<C-Space> ?` toggle
        // rather than close-and-reopen. A **half-typed chord** leaves it up:
        // pressing the leader again with the panel open is somebody reading
        // the panel and choosing from it, and closing it on the first key of
        // the chord it is explaining would hide the menu exactly when it is
        // being used. A focus report is not input at all.
        // Only the overlays that *read*: one that captures was routed above and
        // never reaches here, which is the whole of the difference between the
        // two kinds and why it is one `matches!` on `captures` rather than a
        // rule repeated per variant.
        if self.overlay.is_some()
            && !matches!(d, Dispatch::Focus(_) | Dispatch::Action { .. } | Dispatch::Pending(_))
        {
            self.overlay = None;
            self.needs_paint = true;
        }
        match d {
            Dispatch::ToPane(bytes) => {
                // In the pane's own frame, not the screen's. Only a stream the
                // child holds the mouse for can carry a report at all — when
                // artm holds it the decoder turns them into events and they
                // never reach here — so this is the path where a click has to
                // be moved into the window it was aimed at. See
                // `select::in_pane_coordinates`.
                let bytes = self.in_pane_coordinates(bytes);
                if !bytes.is_empty() {
                    self.forward_to_pane(bytes)?;
                }
            }
            Dispatch::Paste(content) => {
                // Re-wrapped rather than forwarded bare: the decoder consumed
                // the markers, and a program in the pane that distinguishes a
                // paste from typing needs them back.
                let text = String::from_utf8_lossy(&content).into_owned();
                self.forward_to_pane(artm_term::bracketed_paste(&text))?;
            }
            Dispatch::Action { action, count } => self.action(&action, count)?,
            Dispatch::ModeChanged(mode) => {
                self.pending.clear();
                self.insert_means_the_view(mode);
                self.note(unserved_mode(mode).unwrap_or_default());
                // Leaving the modes that read history puts the view back on the
                // live pane. A client left scrolled back with every key going
                // to the shell again would be typing into a screen it is not
                // showing, which is the one thing a scrolled terminal must not
                // let you do.
                if reads_history(mode) {
                    self.enter_copy();
                } else {
                    self.leave_copy()?;
                }
                // A visual mode anchors a selection where the cursor is; `<Esc>`
                // back to copy mode drops it, the way `vim` does, because the
                // alternative is a highlight nothing is extending any more.
                match Shape::from_mode(mode) {
                    Some(shape) => {
                        if let Some(at) = self.copy_cursor {
                            self.marked = Some(Marked::Keys(Visual::begin(shape, at)));
                            self.note(format!("{} — motions extend it, y copies it", shape.name()));
                        }
                    }
                    None => {
                        if matches!(self.marked, Some(Marked::Keys(_))) {
                            self.marked = None;
                        }
                    }
                }
                // Command mode *is* the command line: the mode switch and the
                // prompt are the same event, so there is no window in which the
                // user is in a mode with nothing in it. That window is what
                // made `:` a one-way door — see [`unserved_mode`].
                if mode == Mode::Command {
                    self.open_prompt(
                        Prompt::new("command").with_hint(COMMAND_HINT),
                        Intent::Command,
                    );
                }
                self.needs_paint = true;
            }
            // Not reachable while an overlay has the keyboard, which is the
            // only state a typed key is for.
            Dispatch::Typed(_) => {}
            Dispatch::Pending(chord) => {
                self.pending = chord;
                self.needs_paint = true;
            }
            // The user changed their mind, which is not the same fact as a key
            // that means nothing — so the row does not say the same thing. The
            // panel the chord may have raised goes with it: it was drawn to
            // answer a question that has just been withdrawn.
            Dispatch::Cancelled(chord) => {
                self.pending.clear();
                if self.overlay == Some(Overlay::WhichKey) {
                    self.overlay = None;
                }
                self.note(if chord.is_empty() {
                    "cancelled".to_owned()
                } else {
                    format!("{chord} cancelled")
                });
                self.needs_paint = true;
            }
            Dispatch::Unbound(chord) => {
                self.pending.clear();
                self.note(format!("{chord} is bound to nothing here"));
                self.needs_paint = true;
            }
            Dispatch::Mouse(m) => self.mouse(m),
            // The terminal gained or lost focus. Nothing is drawn for it, but
            // a run on screen in a terminal nobody is looking at has not been
            // looked at: see `note_seen`.
            Dispatch::Focus(focused) => {
                self.focused = focused;
                self.needs_paint = true;
            }
            // The panel it closed was closed above, with every other key that
            // dismisses one; this `<Esc>` was spent on that and does nothing
            // else. See `InputRouter::set_dismissable`.
            Dispatch::Dismissed => {}
        }
        Ok(())
    }

    /// One input event while a prompt or a picker has the keyboard.
    ///
    /// Everything that is not a key or a paste is dropped, the mouse included:
    /// a drag under the box would move a selection in a pane the user cannot
    /// see, and the highlight would be over cells the box is covering.
    fn overlay_input(&mut self, d: Dispatch) -> Result<()> {
        self.needs_paint = true;
        match d {
            Dispatch::Typed(key) => self.overlay_key(key),
            Dispatch::Paste(content) => {
                if let Some(Overlay::Prompt { prompt, .. }) = self.overlay.as_mut() {
                    prompt.paste(&String::from_utf8_lossy(&content));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// One key for the overlay that has the keyboard.
    ///
    /// The overlay is taken out of `self` to answer, because what it asks for
    /// needs the whole of `self` — a request on the socket, a cursor move, a
    /// session to attach to — and it is put back only if it is still open. The
    /// [`Asked`] hop is that shape and nothing more.
    fn overlay_key(&mut self, key: artm_config::Key) -> Result<()> {
        let Some(mut overlay) = self.overlay.take() else { return Ok(()) };
        let mut asked = None;
        let open = match &mut overlay {
            Overlay::Prompt { prompt, intent } => match prompt.key(key) {
                crate::prompt::Outcome::Open => true,
                crate::prompt::Outcome::Cancelled => false,
                crate::prompt::Outcome::Accepted(text) => {
                    asked = Some(Asked::Line(intent.clone(), text));
                    false
                }
            },
            Overlay::Confirm { confirm, doom } => match confirm.key(key) {
                Answer::Open => true,
                // The default, and every key that means it. **Nothing has been
                // sent**: `doom` is dropped with the overlay, which is the
                // whole mechanism behind "nothing is sent until the answer is
                // yes" — there is no half-applied state to undo because there
                // was never any state but this value.
                Answer::No => false,
                Answer::Yes => {
                    asked = Some(Asked::Doom(*doom));
                    false
                }
            },
            Overlay::Picker(picker) => match picker.key(key) {
                Picked::Open => true,
                Picked::Cancelled => false,
                Picked::Taken(choice) => {
                    asked = Some(Asked::Choice(choice));
                    false
                }
                Picked::Edit(choice) => {
                    asked = Some(Asked::Edit(choice));
                    false
                }
            },
            // `<Esc>` abandons the spawn whole: nothing was sent, and the
            // plan goes with the overlay.
            Overlay::Form { form, plan } => match form.key(key) {
                crate::form::Filled::Open => true,
                crate::form::Filled::Cancelled => false,
                crate::form::Filled::Accepted(values) => {
                    asked = Some(Asked::Form(plan.clone(), values));
                    false
                }
            },
            // Refreshed first, so the key acts on the table as drawn now.
            Overlay::Dashboard(picker) => {
                let table = self.table();
                let (header, rows) = table.rows(self.dashboard_cols());
                picker.refresh(table.caption(), rows, Some(header));
                match picker.key(key) {
                    Picked::Open | Picked::Edit(_) => true,
                    Picked::Cancelled => false,
                    Picked::Taken(choice) => {
                        asked = Some(Asked::Choice(choice));
                        false
                    }
                }
            }
            // Unreachable: these two do not capture, so a typed key is never
            // routed to them. Closing is the honest answer if one ever does.
            Overlay::WhichKey | Overlay::EventLog => false,
        };
        if open {
            self.overlay = Some(overlay);
            return Ok(());
        }
        self.close_overlay();
        match asked {
            Some(Asked::Line(intent, text)) => self.perform(&intent, &text),
            Some(Asked::Doom(doom)) => self.doom(doom),
            Some(Asked::Choice(choice)) => self.take(choice),
            Some(Asked::Edit(choice)) => {
                self.edit_spawn(choice);
                Ok(())
            }
            Some(Asked::Form(mut plan, values)) => {
                plan.options = values;
                self.ask_task(plan);
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Put a prompt up and give it the keyboard.
    fn open_prompt(&mut self, prompt: Prompt, intent: Intent) {
        self.router.set_capture(true);
        self.overlay = Some(Overlay::Prompt { prompt, intent });
        self.pending.clear();
        self.clear_note();
        self.needs_paint = true;
    }

    /// Put a picker up and give it the keyboard.
    fn open_picker(&mut self, picker: Picker) {
        self.router.set_capture(true);
        self.overlay = Some(Overlay::Picker(picker));
        self.pending.clear();
        self.clear_note();
        self.needs_paint = true;
    }

    /// Take the overlay down and give the keyboard back.
    ///
    /// Unconditional, so it is safe to call from a path that has already taken
    /// the overlay out. The mode is put back to normal when the overlay *was*
    /// the command line, because `:` is a normal-mode key and command mode with
    /// no prompt in it is the one-way door this client used to have.
    fn close_overlay(&mut self) {
        self.overlay = None;
        self.router.set_capture(false);
        if self.router.mode() == Mode::Command {
            self.router.set_mode(Mode::Normal);
        }
        self.needs_paint = true;
    }

    /// Act on a line somebody finished typing.
    fn perform(&mut self, intent: &Intent, text: &str) -> Result<()> {
        self.needs_paint = true;
        match intent {
            Intent::Label(run) => {
                if text.is_empty() {
                    // Not sent as an empty label: the roster falls back to the
                    // run's id when there is no label, and clearing one is a
                    // different request from setting one.
                    self.note("a label cannot be empty".to_owned());
                    return Ok(());
                }
                self.note(format!("{} is now called {text:?}", self.run_name(*run)));
                self.client.request(&ClientMsg::RunControl {
                    run: *run,
                    action: RunAction::SetLabel { label: text.to_owned() },
                })
            }
            Intent::Send(run) => self.send_to_run(*run, text),
            Intent::NewSession => {
                self.create_session((!text.is_empty()).then(|| text.to_owned()), None)
            }
            Intent::NewWorktreeSession => {
                if text.is_empty() {
                    self.note("a worktree needs a branch name".to_owned());
                    return Ok(());
                }
                self.create_session(None, Some(text.to_owned()))
            }
            Intent::SpawnOnBranch => {
                if text.is_empty() {
                    self.note("a worktree needs a branch name".to_owned());
                    return Ok(());
                }
                self.begin_spawn(Some(text.to_owned()));
                Ok(())
            }
            Intent::SpawnTask(plan) => {
                let task = text.trim();
                self.send_spawn(plan.clone(), (!task.is_empty()).then_some(task)).map(|_| ())
            }
            Intent::Command => self.command(text),
            Intent::Search(toward) => self.submit_search(text, *toward),
        }
    }

    /// Type a line into the pane a run is in.
    ///
    /// **What `run.send_prompt` means here**, which the keymap does not say:
    /// every agent is a child process in a pane's pty, so prompting one *is*
    /// typing into it, and the message is the same [`ClientMsg::Input`] a
    /// keystroke sends. The line is followed by a carriage return, because a
    /// prompt nobody submitted is a prompt that did not happen — and `<CR>`
    /// rather than `\n` because that is the byte a terminal sends for the key
    /// and the pty's own line discipline is what turns it into a newline.
    ///
    /// The same two facts govern it that govern typing ([`Self::forward_to_pane`]
    /// and [`Self::derive_view_lease`]): the pane has to be one of *this*
    /// session's — the daemon resolves a `PaneId` through the attachment and
    /// refuses anything else — and its child has to be alive. There is no third
    /// check for "is the agent ready for this", deliberately: the only fact the
    /// client has is a `TaskState` with a `Confidence`, and the whole argument
    /// of [`crate::status`] is that a maybe must not be acted on as a certainty.
    /// A line typed into a working agent lands in whatever it is running, which
    /// is exactly what typing into its pane would have done.
    fn send_to_run(&mut self, run: RunId, text: &str) -> Result<()> {
        if text.is_empty() {
            self.note("nothing to send".to_owned());
            return Ok(());
        }
        let Some(pane) = self.roster.get(run).map(|e| e.pane) else {
            self.note(format!("{run} is not in the roster any more"));
            return Ok(());
        };
        let Some(summary) = self.panes.iter().find(|s| s.id == pane) else {
            self.note(format!(
                "{} is not in this session; put the cursor on its project and press <CR> to \
                 attach there first",
                self.run_name(run)
            ));
            return Ok(());
        };
        if let Some(code) = summary.exited {
            self.note(format!("pane {pane} exited ({code}); there is nothing in it to type into"));
            return Ok(());
        }
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(b'\r');
        self.note(format!("sent to {}", self.run_name(run)));
        self.client.request(&ClientMsg::Input { pane, bytes })
    }

    /// Ask the daemon for a session, and follow it there.
    ///
    /// Two things about the answer are worth knowing before reading the loop.
    /// `CreateSession` is answered with [`DaemonMsg::Attached`] for the session
    /// it made, and that reply does **not** move this client's attachment — the
    /// daemon keeps sending frames for the session it was already showing. So
    /// the client follows with an `Attach` of its own once it knows the id,
    /// and adopts the reply to *that*; adopting the `CreateSession`'s snapshot
    /// would leave the sidebar pointing at a session the daemon is not sending
    /// anything about. The reply carries no request id, so a `Ping` goes out
    /// just ahead of it as a fence — see [`crate::pending`] for why that ties
    /// the next `Attached` or `Error` to this request and nothing older.
    ///
    /// The folder is the attached session's, when the daemon has said what that
    /// is. "A new session in this project" is what the key is for, and the
    /// alternative — the client's own working directory — is where `artm` was
    /// started, which is rarely where the user is now. With no folder known the
    /// field is left empty and the daemon uses its own, which is the same
    /// answer `artm new` gets.
    ///
    /// A `branch` makes it a worktree session. **This daemon refuses that**
    /// today — `branch` and `from_ref` are answered with "this daemon does not
    /// create worktrees yet", because artm-worktree's create path is not wired
    /// to session creation — and the refusal arrives on the status row like any
    /// other. The client half is here rather than a sentence of its own,
    /// because the sentence would be a guess about a gap in another crate that
    /// the daemon states precisely.
    fn create_session(&mut self, name: Option<String>, branch: Option<String>) -> Result<()> {
        let size = self.bench.view_size(self.screen)?;
        let cwd = self
            .spaces
            .entries()
            .find(|s| Some(s.session) == self.session)
            .and_then(|s| s.cwd.clone());
        let token = self.owed.fence_create();
        self.client.request(&ClientMsg::Ping { token })?;
        self.note(match (&name, &branch) {
            (_, Some(b)) => format!("making a session on {b}"),
            (Some(n), None) => format!("making {n}"),
            (None, None) => "making a session".to_owned(),
        });
        self.client.request(&ClientMsg::CreateSession { name, cwd, size, branch, from_ref: None })
    }

    /// One command line.
    ///
    /// **The command set is deliberately small, and every command is an action
    /// this client already serves.** `:` has been a real mode in
    /// `artm_config::Mode` with nothing behind it since the first commit, and
    /// the two ways to fill it are a command language or a short list; a
    /// language nobody asked for would be a second vocabulary to keep in step
    /// with the keymap, and this one is spelled as the action it runs so there
    /// is one implementation per thing artm does rather than two. What is not
    /// in the list is refused **by name**, with the list, for the same reason
    /// an unimplemented action names itself.
    ///
    /// `:q` is a detach and not a kill, which is the one place this differs
    /// from vim on purpose: the runs are the daemon's and must outlive the
    /// client, and a `:q` that killed a session would be the most expensive
    /// typo in the product.
    fn command(&mut self, line: &str) -> Result<()> {
        let mut parts = line.splitn(2, char::is_whitespace);
        let verb = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().trim().to_owned();
        match verb {
            // A bare `:` and `<CR>`: the user changed their mind, which is
            // what `<Esc>` means and costs them nothing to say this way too.
            "" => Ok(()),
            "detach" | "q" | "quit" => self.action("client.detach", 1),
            "kill-session" => self.action("session.kill", 1),
            "keys" | "help" => self.action("view.which_key", 1),
            "new" => self.create_session((!rest.is_empty()).then_some(rest), None),
            "label" => match self.selected_run() {
                Some(run) if !rest.is_empty() => self.perform(&Intent::Label(run), &rest),
                Some(_) => {
                    self.note("`:label <text>` renames the selected agent".to_owned());
                    Ok(())
                }
                None => {
                    self.note("no agent is selected".to_owned());
                    Ok(())
                }
            },
            other => {
                self.note(format!("`:{other}` is not a command; artm's are {COMMANDS}"));
                Ok(())
            }
        }
    }

    /// Act on a row somebody took out of a picker.
    fn take(&mut self, choice: Choice) -> Result<()> {
        match choice {
            // The same thing `<C-Space> n` does when it lands on an agent: one
            // cursor, one answer, and focus goes to the view because what you
            // came to do is answer it.
            Choice::Agent(run) => {
                self.placing = false;
                self.tree.select_agent(run);
                self.follow_selection();
                self.bench.focus_role(PaneRole::View);
                Ok(())
            }
            Choice::Session(session) => self.attach_to(session),
            Choice::Harness(_) | Choice::Preset(_) => {
                let branch = self.spawn_branch.take();
                match self.spawn_plan(choice, branch) {
                    Some(plan) => self.ask_task(plan),
                    None => self.note("that harness is no longer configured".to_owned()),
                }
                Ok(())
            }
        }
    }

    /// What the dashboard's table is drawn from.
    fn table(&self) -> crate::views::Table<'_> {
        crate::views::Table {
            roster: &self.roster,
            spaces: &self.spaces,
            now_ms: Some(crate::cli::epoch_ms()),
            appearance: self.appearance,
            unicode: self.caps.unicode,
        }
    }

    /// The width the dashboard's rows are laid out to: the box's inside, on
    /// the area the panels are drawn in.
    fn dashboard_cols(&self) -> usize {
        Workbench::split_status(self.screen)
            .map_or(80, |(area, _)| usize::from(area.w).saturating_sub(4))
    }

    /// The agents this client knows of, as a list to choose from.
    ///
    /// Every agent in the roster, in the roster's own order and drawn with the
    /// roster's own line, so the picker and the sidebar cannot disagree about
    /// what an agent is called or what it is doing. An agent in another session
    /// is in the list: taking it moves the cursor, and the view then says that
    /// going there is a keystroke, which is the same thing the sidebar says.
    fn agent_picker(&self) -> Picker {
        let rows = self
            .roster
            .sorted()
            .iter()
            .map(|e| {
                // The project after the name, because the list spans every
                // project and two agents can share a label.
                let line = e.line(AGENT_NAME_COLS);
                let text = match e.session {
                    Some(session) => {
                        let pad = usize::from(AGENT_NAME_COLS)
                            .saturating_sub(crate::paint::width_of(&line));
                        format!("{line}{}  {}", " ".repeat(pad), self.project_name(session))
                    }
                    None => line,
                };
                crate::picker::Row::new(text, Choice::Agent(e.run))
            })
            .collect();
        let picker = Picker::new("agents", rows).entering("shows it");
        match self.tree.selected_agent() {
            Some(run) => picker.starting_at(Choice::Agent(run)),
            None => picker,
        }
    }

    /// The sessions this daemon holds, as a list to choose from.
    fn session_picker(&self) -> Picker {
        let rows = self
            .spaces
            .sorted()
            .iter()
            .map(|s| {
                // Said in words at the end, not with a `▸` in front: a
                // pointer in a list reads as the cursor, and the current row
                // already has the band and the edge.
                let mut label = s.label().to_owned();
                let counts = s.counts();
                if !counts.is_empty() {
                    label = format!("{label} · {counts}");
                }
                if Some(s.session) == self.session {
                    label.push_str(" · here");
                }
                crate::picker::Row::new(label, Choice::Session(s.session))
            })
            .collect();
        let picker = Picker::new("projects", rows).entering("switches to it");
        match self.session {
            Some(session) => picker.starting_at(Choice::Session(session)),
            None => picker,
        }
    }

    /// One mouse report: click to focus, drag to select, release to copy.
    ///
    /// Only reachable under `ui.mouse = "artm"`: in the other two modes the
    /// decoder does not turn a report into an event at all, and the bytes go to
    /// the pane or are never asked for. See [`Self::follow_modes`].
    ///
    /// The click half is routed by position through the layout's own rects, so
    /// it agrees with what is on the screen by construction. The selection half
    /// is the shell pane's alone: the other two panes are artm's own text, and
    /// a selection there would be a selection of a roster line, which is a
    /// different feature with a different answer (the run's id, probably) and
    /// no demand behind it.
    ///
    /// A **wheel** report is still ignored, and the reason has narrowed rather
    /// than gone. The rows it would scroll to now arrive — `[` plus `<C-u>` is
    /// the keyboard way — but a wheel notch is not a mode change, so scrolling
    /// on it would put the pane in the past while insert mode went on typing
    /// into it, and it would silently replace whatever the user had selected.
    /// Acting on it as a *click* is what the decoder used to make it look like,
    /// which was worse than both. Binding it wants copy mode's cursor first.
    fn mouse(&mut self, m: artm_term::MouseEvent) {
        if m.wheel.is_some() {
            return;
        }
        // Under `auto` the mouse is artm's only while the focused pane's child
        // has not asked for it. The decoder is told the same thing by
        // `follow_modes`, so in practice a report should not arrive here while
        // the child holds the mouse; this is the second half of that decision,
        // stated where the gesture is interpreted rather than trusted to the
        // mode negotiation having already happened.
        if !self.artm_holds_the_mouse() {
            return;
        }
        if m.is_press() {
            if let Ok(rects) = self.bench.rects(self.screen)
                && let Some((role, _)) =
                    rects.into_iter().find(|(_, r)| r.contains(Pos::new(m.col, m.row)))
            {
                self.bench.focus_role(role);
                self.leave_insert_for_the_sidebar();
                self.needs_paint = true;
            }
            // A press replaces whatever was selected. **A press that lands
            // outside the view starts no selection** — it only clears the old
            // one and moves focus.
            //
            // It used to start one, because `view_pos` clamped every report
            // into the view's rect: pressing in the sidebar and dragging began
            // a selection of shell output the pointer had never touched. The
            // clamping is right *during* a drag, where leaving the pane means
            // "keep going to the edge", and wrong at the press, where it
            // invents a gesture the user did not make. So the press asks
            // whether the pointer is actually in the view, and the drag clamps.
            // This is also what makes ADR-0044's "a selection never crosses a
            // pane" true at the start of a gesture and not only at its end.
            self.marked = self.view_pos_strict(m).map(Selection::begin).map(Marked::Mouse);
            self.needs_paint = true;
            return;
        }
        let Some(pos) = self.view_pos(m) else { return };
        if m.is_drag() {
            if let Some(Marked::Mouse(sel)) = self.marked.as_mut() {
                sel.extend(pos);
                self.needs_paint = true;
            }
            return;
        }
        if m.is_release()
            && let Some(Marked::Mouse(sel)) = self.marked.as_mut()
            && sel.phase() == Phase::Dragging
        {
            sel.extend(pos);
            sel.settle();
            self.needs_paint = true;
            // Copy on select, which is the request. An empty selection — a
            // plain click — is deliberately not a copy: see `yank`.
            self.yank();
        }
    }

    /// Move any mouse report in a stream bound for the pane into the pane's own
    /// coordinates.
    ///
    /// The translation itself is a pure function with its own tests; this is
    /// the half that knows where the pane is. With no view rect to translate
    /// against the bytes go as they are: a client that dropped a keystroke
    /// because it could not find a rectangle would be a worse bug than an
    /// untranslated click.
    fn in_pane_coordinates(&self, bytes: Vec<u8>) -> Vec<u8> {
        let Ok(rect) = self.bench.content_rect(self.screen, PaneRole::View) else {
            return bytes;
        };
        crate::select::in_pane_coordinates(&bytes, Pos::new(rect.x, rect.y), rect.size())
    }

    /// Whether this client, rather than the pane's child, is interpreting the
    /// mouse right now.
    ///
    /// A function rather than a field because under `auto` the answer changes
    /// with the focused pane's own modes, which change as its child runs.
    fn artm_holds_the_mouse(&self) -> bool {
        use artm_config::schema::MouseMode;
        use artm_grid::ModeFlags;
        const MOUSE: ModeFlags = ModeFlags::MOUSE_CLICK
            .union(ModeFlags::MOUSE_DRAG)
            .union(ModeFlags::MOUSE_MOTION)
            .union(ModeFlags::MOUSE_SGR);
        match self.mouse {
            MouseMode::Off | MouseMode::Passthrough => false,
            MouseMode::Artm => true,
            MouseMode::Auto => self
                .bench
                .view_pane()
                .and_then(|p| self.mirror.get(p))
                .is_none_or(|m| (m.grid().modes() & MOUSE).is_empty()),
        }
    }

    /// Where a mouse report is in the shell pane's own coordinates.
    ///
    /// Clamped into the pane rather than rejected outside it, because a drag
    /// that leaves the pane means "keep going to the edge" and not "stop
    /// selecting" — which is what every terminal does and what a user who
    /// overshoots expects. `None` only when there is no view to be in.
    fn view_pos(&self, m: artm_term::MouseEvent) -> Option<Pos> {
        // The content rect: the pane's last column is its rule, and a click on
        // it is a click on the pane's edge rather than on the cell the grid
        // holds one column further right, which does not exist.
        let rect = self.bench.content_rect(self.screen, PaneRole::View).ok()?;
        if rect.is_empty() {
            return None;
        }
        let col = m.col.clamp(rect.x, rect.x.saturating_add(rect.w - 1));
        let row = m.row.clamp(rect.y, rect.y.saturating_add(rect.h - 1));
        Some(Pos::new(col - rect.x, row - rect.y))
    }

    /// The same, but `None` when the pointer is not actually in the view.
    ///
    /// The difference between the two is the difference between a press and a
    /// drag. A drag that leaves the pane means "keep going to the edge", so it
    /// clamps; a **press** outside the pane is not a selection in it, and
    /// clamping one invents a gesture nobody made.
    fn view_pos_strict(&self, m: artm_term::MouseEvent) -> Option<Pos> {
        let rect = self.bench.content_rect(self.screen, PaneRole::View).ok()?;
        if rect.is_empty() || !rect.contains(Pos::new(m.col, m.row)) {
            return None;
        }
        Some(Pos::new(m.col - rect.x, m.row - rect.y))
    }

    /// Queue what is selected for the clipboard.
    ///
    /// **The keyboard's selection when there is one, the mouse's otherwise** —
    /// which is not a priority rule so much as a consequence of there being one
    /// field: see [`Marked`]. A keyboard selection is read out of whatever is
    /// being *drawn*, window or live viewport, because that is the grid its
    /// absolute lines were resolved against; the mouse's is read out of the
    /// live grid, because screen cells are the only thing it has.
    ///
    /// An empty selection queues nothing *and clears nothing*. A single click
    /// is a focus gesture, and a clipboard emptied by one would lose whatever
    /// the user copied a minute ago for a click they made to look at something
    /// — so the honest answer to "copy nothing" is to leave the clipboard
    /// alone. `copy.yank` from the keymap lands here too, and says so when
    /// there is nothing selected, because a key that silently does nothing is
    /// indistinguishable from a key artm never received.
    fn yank(&mut self) {
        let text = match self.marked {
            Some(Marked::Keys(v)) => self.copy_window().map(|w| v.text(w)).unwrap_or_default(),
            Some(Marked::Mouse(s)) if !s.is_empty() => self
                .bench
                .view_pane()
                .and_then(|p| self.mirror.get(p))
                .map(|m| s.text(m.grid()))
                .unwrap_or_default(),
            Some(Marked::Mouse(_)) | None => String::new(),
        };
        self.copy_text(text);
    }

    /// Queue the cursor's whole line: `Y`.
    ///
    /// Not a one-line visual selection, though the text is the same: building
    /// one would mean entering and leaving a mode to serve a key that is not a
    /// mode, and `Y` with nothing selected is exactly the case `y` cannot
    /// serve.
    fn yank_line(&mut self) {
        let text = match (self.copy_cursor, self.copy_window()) {
            (Some(cur), Some(w)) => w.text(cur.line),
            _ => String::new(),
        };
        self.copy_text(text);
    }

    /// Hand text to the clipboard hop, or say there was none.
    fn copy_text(&mut self, text: String) {
        if text.is_empty() {
            self.note(artm_term::Copied::Nothing.describe());
            self.needs_paint = true;
            return;
        }
        self.copy_request = Some(text);
    }

    /// Hand a queued copy to the terminal and say what happened.
    ///
    /// The report is what artm *did*: an OSC 52 has no reply, so a terminal
    /// that does not implement it — or has it switched off, which is both a
    /// sensible default and a common one, since the same mechanism can be used
    /// to *read* a clipboard — is indistinguishable from one that obliged.
    /// Claiming the text was copied would be a claim about the terminal that
    /// nothing in this process is in a position to make.
    fn flush_copy<B: RenderBackend>(&mut self, backend: &mut B) -> Result<()> {
        let Some(text) = self.copy_request.take() else { return Ok(()) };
        // Both routes, because they fail in opposite situations: the sequence
        // crosses ssh and may be switched off at the terminal, and the helper
        // always works and only on this machine. Neither failure is visible
        // from here, so what the row says is what artm did on each.
        let sent = backend.set_clipboard(&text)?.describe();
        let handed = self.clipboard.as_mut().map(|helper| helper.write(&text));
        self.note(match handed.as_ref().and_then(artm_term::clipboard::Handoff::describe) {
            Some(via) => format!("{via}; {sent}"),
            None => sent,
        });
        self.needs_paint = true;
        Ok(())
    }

    /// Queue a notification for a transition the user asked to be told about.
    ///
    /// **The product's reason to exist, off-screen.** `AwaitingInput` is the
    /// state `crate::workbench` calls "the state the whole product exists to
    /// surface", and until now artm surfaced it on screen and nowhere else: a
    /// user looking at another window had no channel at all. `[notify]` was
    /// fully specified, had considered defaults, and had no consumer anywhere
    /// in the workspace.
    ///
    /// Only a `StateChanged` *into* a state in `notify.on`, and only when the
    /// state actually moved -- the daemon's `change_state` already refuses a
    /// no-op transition, so this is a second guard against a resend rather than
    /// the only one.
    ///
    /// `min_interval` is enforced here rather than at the write, so a burst of
    /// transitions costs one notification and not one suppressed write per
    /// event. The **bell is not rate-limited**: it is one byte, it is the
    /// signal a user with notifications switched off is relying on, and a
    /// suppressed bell is a missed agent.
    fn queue_notification(&mut self, ev: &Event) {
        let Payload::Run(RunEvent::StateChanged { run, from, to, duration_in_prev_ms, .. }) =
            &ev.payload
        else {
            return;
        };
        if from == to {
            return;
        }
        let bell = self.notify.bell == Some(*to);
        let wanted = self.notify.on.contains(to);
        if !bell && !wanted {
            return;
        }
        // **The bell and the sequence are rate-limited separately, and only one
        // of them is.** `min_interval` exists so that five runs finishing
        // together cost one notification rather than five, which is a real
        // problem for a desktop notification that stacks and has to be
        // dismissed. A bell is one byte, it leaves nothing behind, and it is
        // the signal a user with notifications switched off is relying on -- so
        // a suppressed bell is a missed agent and nothing is gained.
        let interval = Duration::from_millis(self.notify.min_interval.0);
        let too_soon = self
            .notified_at
            .is_some_and(|at| Instant::now().saturating_duration_since(at) < interval);
        let sending = wanted && !too_soon;
        if !sending && !bell {
            return;
        }
        let (title, body) = if sending {
            let entry = self.roster.get(*run);
            let label = entry.map_or_else(|| run.to_string(), |e| e.name().to_owned());
            let pane = entry.map_or_else(String::new, |e| e.pane.to_string());
            let vars = |template: &str| -> String {
                template
                    .replace("${session}", &self.session_name)
                    .replace("${pane}", &pane)
                    .replace("${state}", to.as_str())
                    .replace("${label}", &label)
                    .replace("${duration}", &crate::dash::human_ms(*duration_in_prev_ms))
            };
            self.notified_at = Some(Instant::now());
            (vars(&self.notify.title), vars(&self.notify.body))
        } else {
            // Bell only, because either the user asked to be *rung* for this
            // state without being told about it, or the interval has swallowed
            // the telling. Empty text means `notify::sequence` writes nothing.
            (String::new(), String::new())
        };
        self.pending_notifications.push((title, body, bell));
    }

    /// Write whatever [`Self::queue_notification`] queued.
    ///
    /// Beside [`Self::flush_copy`] in [`Self::step`], for the same reason: this
    /// is not part of the picture, and the case it exists for is precisely a
    /// client that is not drawing frames because nothing on its screen moved.
    ///
    /// The status row is **not** told. A notification is for a user who is
    /// looking somewhere else; one who is looking at artm can already see the
    /// row change colour, and a note saying "notification sent" would spend the
    /// one line of feedback the client has on news the screen already carries.
    fn flush_notifications<B: RenderBackend>(&mut self, backend: &mut B) -> Result<()> {
        for (title, body, bell) in std::mem::take(&mut self.pending_notifications) {
            backend.notify(self.notify_protocol, &title, &body, bell)?;
        }
        Ok(())
    }

    /// The selection's highlight, as rects in the view's coordinates.
    #[must_use]
    fn highlight(&self) -> Vec<(PaneRole, artm_core::Rect)> {
        let Ok(rect) = self.bench.content_rect(self.screen, PaneRole::View) else {
            return Vec::new();
        };
        let rects = match self.marked {
            Some(Marked::Mouse(sel)) => sel.rects(rect.size()),
            // Resolved against the window being drawn, so a selection whose
            // ends are off it is highlighted for the part that is on it.
            Some(Marked::Keys(v)) => {
                self.copy_window().map(|w| v.rects(w, rect.size())).unwrap_or_default()
            }
            None => Vec::new(),
        };
        rects.into_iter().map(|r| (PaneRole::View, r)).collect()
    }

    /// Forward bytes to the view's child, or say why not.
    ///
    /// The keystrokes that answer an agent go to the pane that agent is in,
    /// which is whatever the sidebar's cursor is on. The sidebar itself is
    /// artm's own text and takes no typing.
    fn forward_to_pane(&mut self, bytes: Vec<u8>) -> Result<()> {
        let role = self.bench.focus();
        if !role.is_mirrored() {
            // The key that works from here: bare `l` is a command only
            // outside insert mode, and naming it in insert mode sent the user
            // round the same refusal again.
            let key = if self.router.mode() == Mode::Insert { "<C-Space> l" } else { "l" };
            self.note(format!("the {} pane takes no typing; {key} focuses the view", role.title()));
            self.needs_paint = true;
            return Ok(());
        }
        let Some(pane) = self.bench.bound_pane(role) else {
            self.note(match self.tree.cursor() {
                None => {
                    "nothing is selected; <C-Space> n jumps to an agent that is waiting".to_owned()
                }
                Some(_) => "the view is not on something you can type into".to_owned(),
            });
            self.needs_paint = true;
            return Ok(());
        };
        // A dead pane is answered here rather than by the daemon. The daemon's
        // refusal — "pane … has no child to type into" — is accurate and
        // useless: it names the state and not the way out, and it arrives again
        // for every single keystroke. The client knows the same fact from
        // `PaneSummary::exited` and knows what the user can do about it, so it
        // says that instead and sends nothing.
        if let Some(code) = self.panes.iter().find(|s| s.id == pane).and_then(|s| s.exited) {
            self.note(format!("pane {pane} exited ({code}); there is nothing in it to type into"));
            self.needs_paint = true;
            return Ok(());
        }
        if self.bench.lease_of(role).could_claim() {
            self.bench.set_lease(LeaseView::Mine);
            self.needs_paint = true;
        }
        if !self.bench.lease_of(role).may_type() {
            self.note(self.bench.lease_of(role).describe().to_owned());
            self.needs_paint = true;
            return Ok(());
        }
        let submits = bytes.last() == Some(&b'\r');
        self.client.request(&ClientMsg::Input { pane, bytes })?;
        if submits {
            self.submitted_to_view();
        }
        Ok(())
    }

    /// An Enter went to the view. If it is an agent's, that may be a message
    /// sent, and a message sent is when the agent steps aside.
    ///
    /// An agent that reports its state is believed: the view moves when it
    /// says it is working, and not on a `/command` that started nothing. One
    /// that reports nothing — a `claude` with no hooks — gives the client
    /// nothing better than the key, so the key is what moves it.
    fn submitted_to_view(&mut self) {
        if !self.steps_aside {
            return;
        }
        let Some(run) = self.tree.selected_agent() else { return };
        let reports = self.reported.contains(&run)
            || self.roster.get(run).and_then(|e| e.harness()) == Some("artm-agent");
        if reports {
            self.submitted = Some((run, Instant::now()));
        } else {
            self.step_aside(run);
        }
    }

    /// Put the view back on the shell, because `run` has its message.
    fn step_aside(&mut self, run: RunId) {
        self.submitted = None;
        let Some(focus) = self.session_focus else { return };
        if self.step_to_shell(focus) {
            let key = self
                .router
                .keymap()
                .chord_for(Mode::Normal, "agent.swap")
                .map_or_else(|| "agent.swap".to_owned(), |c| c.to_string());
            self.note(format!("{} is on it; {key} goes back", self.run_name(run)));
        }
    }

    /// Put the cursor on the shell row last used, or failing that on
    /// `fallback` if it is a shell, or on any shell of this session. Returns
    /// whether there was one.
    fn step_to_shell(&mut self, fallback: artm_core::PaneId) -> bool {
        let is_shell = |panes: &[artm_proto::PaneSummary], p: artm_core::PaneId| {
            panes.iter().any(|q| q.id == p && q.run.is_none() && q.exited.is_none())
        };
        let target = self
            .last_shell
            .filter(|p| is_shell(&self.panes, *p))
            .or_else(|| Some(fallback).filter(|p| is_shell(&self.panes, *p)))
            .or_else(|| {
                self.panes.iter().find(|q| q.run.is_none() && q.exited.is_none()).map(|q| q.id)
            });
        let Some(pane) = target else { return false };
        self.placing = false;
        self.tree.select(crate::tree::Node::Terminal(pane));
        self.follow_selection();
        self.bench.focus_role(PaneRole::View);
        self.needs_paint = true;
        true
    }

    /// `agent.swap`: from an agent to your shell, and from anywhere else to
    /// the agent that most wants you — one waiting on you, else the one you
    /// last looked at, else the first in this project.
    fn swap_place(&mut self) {
        if self.tree.selected_agent().is_some() {
            let Some(focus) = self.session_focus else { return };
            if !self.step_to_shell(focus) {
                self.note("this project has no shell to go back to".to_owned());
            }
            return;
        }
        let session = self.session;
        let here = |e: &crate::status::RosterEntry| session.is_some() && e.session == session;
        let target = session
            .and_then(|s| self.roster.inbox_in(s).first().copied())
            .or_else(|| self.last_run.filter(|r| self.roster.get(*r).is_some_and(here)))
            .or_else(|| self.roster.entries().find(|e| here(e)).map(|e| e.run));
        match target {
            Some(run) => {
                self.placing = false;
                self.tree.select_agent(run);
                self.follow_selection();
                self.bench.focus_role(PaneRole::View);
            }
            None => self.note("no agent to go to; run one from your shell, or press g".to_owned()),
        }
    }

    /// One keymap action.
    ///
    /// The ones that are served are the ones that need nothing this client
    /// does not have. Everything else names itself on the status row: see the
    /// module doc for why that beats doing nothing.
    fn action(&mut self, action: &str, count: u32) -> Result<()> {
        self.pending.clear();
        self.needs_paint = true;
        // Every action closes whatever overlay is up; the three `view.*`
        // actions are the ones that then open their own, which is what makes
        // each binding a toggle rather than a key that redraws what is already
        // there — and what makes `<C-Space> e` with the dashboard up a switch
        // rather than two panels. What it closes is always one of those three:
        // an action cannot arrive while a prompt or a picker is up, because
        // those have the keyboard.
        let was_open = self.overlay.take();
        let area = Workbench::split_status(self.screen).map(|(a, _)| a).ok();
        // Copy mode's motions, resolved by name in `copy::Motion` rather than
        // listed again here, so a motion added to `DEFAULT_BINDINGS` and not
        // served fails a test instead of naming itself on the status row.
        if let Some(m) = Motion::from_action(action) {
            return self.motion(m, count);
        }
        match action {
            "client.detach" => {
                self.client.request(&ClientMsg::Detach)?;
                self.exit = Some(Exit::Detached);
            }
            // **Through the same question `d` asks, and for the same
            // reason.** `Q` used to kill every agent and every shell in the
            // project on one keystroke with nothing in between. That is worse
            // than the `d`-next-to-the-detach trap this tree already reasoned
            // its way out of ("two keys a letter apart, one of them
            // destructive, is a trap whichever way round you learn them"),
            // because `q` leaves the mode in five modes -- `copy`, `visual`,
            // `visual-line`, `visual-block` and `pane-resize` -- so the muscle
            // memory being trained is *press q to get out*, and the shifted
            // neighbour of that key ended the project.
            //
            // The case for a confirmation does not depend on which key asked
            // it, and `describe_project` returning `None` for a project with
            // nothing alive in it means a user with nothing running still pays
            // nothing. Same path, same sentence, same `Doom`.
            "session.kill" => match self.session {
                Some(session) => match self.describe_project(session) {
                    Some(question) => {
                        self.open_confirm(Confirm::new(question), Doom::Project(session))
                    }
                    None => self.doom(Doom::Project(session))?,
                },
                None => self.note("this client is not attached to a session".to_owned()),
            },
            // `j` and `k` in a list move the cursor, which is what everybody
            // will try first; with the view focused they are what they always
            // were, a geometric focus move that finds nothing above or below.
            "pane.focus_up" | "pane.focus_down" if self.bench.focus() == PaneRole::Tree => {
                let delta = if action.ends_with("up") { -1 } else { 1 };
                self.move_cursor(delta * i32::try_from(count.max(1)).unwrap_or(1));
            }
            "pane.focus_left" | "pane.focus_right" | "pane.focus_up" | "pane.focus_down" => {
                if let Some(area) = area
                    && let Some(dir) = focus_dir(action)
                    && !self.bench.focus_dir(area, dir)
                {
                    self.note(format!("nothing to the {} of here", dir_name(dir)));
                }
                self.leave_insert_for_the_sidebar();
            }
            "pane.equalize" => {
                self.bench.equalize();
                self.resize_view()?;
            }
            "pane.resize_left" | "pane.resize_right" | "pane.resize_up" | "pane.resize_down" => {
                if let Some(dir) = resize_dir(action) {
                    let delta = i16::try_from(count).unwrap_or(i16::MAX);
                    // Two different dividers answer to these keys, and which
                    // one depends on where the focus is — because that is the
                    // one the user is looking at. In the sidebar it is the
                    // sidebar's own boundary, which is this client's and
                    // nobody else's. In the view it is a divider inside the
                    // *session*, which belongs to the daemon and to every
                    // other client attached to it.
                    if self.bench.focus() == PaneRole::Tree {
                        if self.bench.resize_focus(dir, delta) {
                            self.resize_view()?;
                        } else {
                            self.note("the sidebar is already as wide as it goes".to_owned());
                        }
                    } else {
                        self.resize_session(dir, delta)?;
                    }
                }
            }
            // The layout keys went on 2026-12-28: this client draws one view,
            // so a split made a pane nobody could see. The loader already
            // drops a user's binding to one of these and warns about it; this
            // arm is for a `sequence` that still names one.
            removed if artm_config::keymap::REMOVED_ACTIONS.contains(&removed) => {
                self.note(format!(
                    "{removed} was removed: artm draws one view, so there is no layout to change"
                ));
            }
            // The *cursor*, for the same reason `pane.focus_*` moves this
            // client's focus rather than the session's: see `move_cursor`.
            "pane.next" => self.move_cursor(i32::try_from(count.max(1)).unwrap_or(1)),
            "pane.prev" => self.move_cursor(-i32::try_from(count.max(1)).unwrap_or(1)),
            // `t`, `<Tab>`, `<S-Tab>`. All three are requests, not local changes:
            // **the active window is the session's**, so the daemon applies
            // them and every attached client is told in the same `Attached`.
            //
            // The same stance as every layout request, and it is the expensive
            // half of the decision. Two clients on one session share a tab, so
            // one of them pressing `<Tab>` moves the other's screen — where a
            // **scroll** position, decided the other way in root ADR-0041, is
            // this client's alone. The difference is what the state costs: a
            // scroll position is an offset into a pane's own history and
            // keeping one per client costs a `u32` and no geometry at all,
            // while the daemon lays **one** window out into the area the
            // attachment sent and resizes only that window's grids. A
            // per-client active window is per-client geometry over one shared
            // set of grids — a second session model, not a field moved. The
            // session's focused pane and its zoom are already shared for the
            // same reason, and a tab that was private while the focus inside it
            // was not would be the inconsistent answer.
            "tab.new" => self.window_op(LayoutOp::NewWindow)?,
            "tab.next" | "tab.prev" => {
                let step = i16::try_from(count.max(1)).unwrap_or(i16::MAX);
                let delta = if action.ends_with("prev") { -step } else { step };
                self.window_op(LayoutOp::CycleWindow { delta })?;
            }
            "agent.focus_next_awaiting" => self.jump_awaiting(false)?,
            "agent.focus_prev_awaiting" => self.jump_awaiting(true)?,
            "agent.next_changed" => self.jump_changed(false),
            "agent.prev_changed" => self.jump_changed(true),
            // The cursor, explicitly, for a user who would rather not change
            // which pane has focus to move it.
            "agent.next_pane" => self.move_cursor(i32::try_from(count.max(1)).unwrap_or(1)),
            "agent.prev_pane" => self.move_cursor(-i32::try_from(count.max(1)).unwrap_or(1)),
            "agent.swap" => self.swap_place(),
            "agent.picker" => self.open_picker(self.agent_picker()),
            "session.picker" => self.open_picker(self.session_picker()),
            // The two pickers whose rows this client does not hold, and the
            // tree is still the answer for both. A `workspace.picker` would be
            // a list of `WorkspaceId`s: nothing on the wire names a workspace
            // — `SessionSummary` carries the id and there is no
            // `ListWorkspaces` — so the rows would be opaque numbers. A
            // `worktree.picker` has a listing to draw (`ListWorktrees`), and
            // nothing to do with a row once it is taken: the only message that
            // takes a `WorktreeId` is `RemoveWorktree`, and a picker whose one
            // gesture is deletion is not what this key means.
            "workspace.picker" | "worktree.picker" => {
                self.bench.focus_role(PaneRole::Tree);
                self.leave_insert_for_the_sidebar();
                if self.tree.cursor().is_none() {
                    self.move_cursor(1);
                }
                self.note(match action {
                    "workspace.picker" => {
                        "the sidebar is the chooser; nothing on the wire names a workspace yet"
                            .to_owned()
                    }
                    _ => "the sidebar is the chooser; `artm worktree ls` lists worktrees, and \
                          nothing on the wire takes one but a removal"
                        .to_owned(),
                });
            }
            "session.attach_selected" => self.attach_selected()?,
            // `<CR>`: go into whatever you are pointing at.
            //
            // One action and not two bindings, because the keymap is keyed by
            // `(Mode, Chord)` and `<CR>` therefore gets exactly one entry in
            // normal mode — see
            // [ADR-0046](../../SPEC.md#adr-0046--a-binding-can-be-live-in-one-place-and-not-another).
            // It used to get two, `mode.insert` and then
            // `session.attach_selected`, and the map kept the last, so the
            // first was dead from the day it was written and `<CR>` could not
            // enter a pane. The focus decides what "in" means, the same way
            // `pane.focus_up` has always meant one thing in the sidebar and
            // another in the view.
            "tree.enter" => self.enter_selected()?,
            "agent.spawn" => self.begin_spawn(None),
            "agent.spawn_in_new_worktree" => self.open_prompt(
                Prompt::new("branch for a new agent's worktree"),
                Intent::SpawnOnBranch,
            ),
            "run.set_label" => match self.selected_run() {
                Some(run) => {
                    let was = self.roster.get(run).map_or("", |e| e.label.as_str()).to_owned();
                    self.open_prompt(
                        Prompt::new(format!("new label for {}", self.run_name(run)))
                            .with_text(&was),
                        Intent::Label(run),
                    );
                }
                None => self.note("there is no agent to rename".to_owned()),
            },
            "run.send_prompt" => match self.selected_run() {
                Some(run) => {
                    let title = format!("send to {}", self.run_name(run));
                    self.open_prompt(Prompt::new(title), Intent::Send(run));
                }
                None => self.note("there is no agent to send to".to_owned()),
            },
            // Refused rather than half-done. See [`BROADCAST_REFUSAL`].
            "agent.broadcast" => self.note(BROADCAST_REFUSAL.to_owned()),
            "session.new" => self.open_prompt(
                Prompt::new("name for a new project")
                    .with_hint("<CR> accepts · empty lets the daemon name it · <Esc> abandons"),
                Intent::NewSession,
            ),
            "worktree.new_session" => self.open_prompt(
                Prompt::new("branch for a new project's worktree"),
                Intent::NewWorktreeSession,
            ),
            // Whatever is selected, by either hand: see `yank` and [`Marked`].
            "copy.yank" => {
                self.yank();
                // `y` in a visual mode ends it, the way `vim` does: the
                // selection has been taken, so leaving the highlight up would
                // leave a region on the screen that the next motion would go
                // on extending. Done here rather than through a `mode.*`
                // binding because the keymap cannot make one key both act and
                // switch, and `ModeChanged` is not dispatched for a mode this
                // loop sets itself — so the selection is dropped in the same
                // breath rather than relying on one.
                if Shape::from_mode(self.router.mode()).is_some() {
                    self.router.set_mode(Mode::Copy);
                    self.marked = None;
                }
            }
            "copy.yank_line" => self.yank_line(),
            // The two ends of the *retained* history, which is the one pair
            // whose answer the client cannot compute: how far back there is to
            // go is the daemon's, so these ask and then take their cursor from
            // the window that comes back. `g g` is also the way to re-pin a
            // cursor whose frame slipped behind a dropped delta.
            "copy.top" => {
                self.pin_cursor_to(Toward::Older);
                if !self.scroll(ScrollTarget::Top)? {
                    self.pin_cursor();
                }
            }
            "copy.bottom" => {
                self.pin_cursor_to(Toward::Newer);
                // `Bottom` is the one target that takes effect locally before
                // it is sent — see [`Self::scroll`] — so the rows the cursor
                // belongs on are already here and it is pinned either way.
                self.scroll(ScrollTarget::Bottom)?;
                self.pin_cursor();
            }
            // Bound, and refused by name rather than guessed at.
            //
            // A shell prompt *is* marked in this tree — artm-shell frames the
            // agent's bash with nonce-signed OSC 133, which is how a turn knows
            // where a command began — but nothing carries that mark to a
            // client. `artm-grid` counts OSC 133 as unhandled and keeps no
            // per-row attribute for it, `SnapshotRow` is runs and a wrapped
            // flag, and so the rows this client holds say nothing about which
            // of them is a prompt. The other way to answer `g p` is to match
            // `$` or `❯` against the rendered text, and that is exactly the
            // screen-scraping ADR-0030 took out of this project: what artm
            // reports, it did or observed. So this says what it would take —
            // a prompt mark retained per row and carried in the snapshot —
            // rather than being right about bash and wrong about everything
            // else.
            "copy.prev_prompt" | "copy.next_prompt" => {
                self.note(
                    "nothing in a client's rows says which of them is a prompt: \
                             artm-shell marks prompts with OSC 133, artm-grid keeps no per-row \
                             mark for it and the snapshot carries none, and matching $ against \
                             the screen would be the screen-scraping ADR-0030 removed"
                        .to_owned(),
                );
            }
            // Bound, and the refusal is the decision.
            //
            // "Open" means handing something to a program, and this client
            // spawns no programs: `main.rs` is the only place in the crate that
            // starts a process, and a key that shelled out to `xdg-open` would
            // be running a program chosen by text on a screen an agent's own
            // output controls. The other half is that artm cannot tell what is
            // under the cursor: a terminal that can open a link knows it is a
            // link because the program *said* so with an OSC 8 hyperlink, which
            // `artm-grid` also counts as unhandled, and matching text against a
            // URL shape would be the same guess by another name. Yanking the
            // line (`Y`) is what there is, and it says so.
            "copy.open_under_cursor" => {
                self.note(
                    "artm never spawns a program a key chose from text on a screen, and \
                             nothing marks what is under the cursor: OSC 8 hyperlinks are not \
                             retained per cell. Y yanks the line and your own tools open it"
                        .to_owned(),
                );
            }
            "search.forward" => self.begin_search(Toward::Newer),
            "search.backward" => self.begin_search(Toward::Older),
            "search.next" => self.repeat_search(false)?,
            "search.prev" => self.repeat_search(true)?,
            "run.interrupt" => self.control(RunAction::Interrupt)?,
            "run.kill" => self.control(RunAction::Kill)?,
            "run.restart" => self.control(RunAction::Restart)?,
            // Bound, and deliberately without a verb behind it.
            //
            // Cancelling a *turn* means telling a turn loop to abandon the
            // decision it is executing. Since
            // [ADR-0038](../../artm-agent/SPEC.md) that loop runs inside the
            // agent's own process, and the only thing the daemon can say to
            // that process is a signal — which is `run.interrupt`, to the
            // byte. A `RunAction::Cancel` would therefore be a second name for
            // the first rung of the ladder, and a wire variant that means
            // nothing is permanent at 1.0 whether or not anything ever sends
            // it. A key that says why is the cheaper honesty. See
            // artm-proto's SPEC.
            "run.cancel" => {
                self.note(
                    "there is no cancel rung: an agent's turn loop runs in its own \
                             process and a signal is all the daemon can send it, so cancelling a \
                             turn is <C-Space> I (run.interrupt). <C-Space> X (run.kill) ends the \
                             run instead."
                        .to_owned(),
                );
            }
            // `d` with the sidebar focused. The binding carries
            // `when = { focus = "tree" }`, so this never arrives from the view
            // — but the guard is cheap and a user's own `keymap.toml` can bind
            // `tree.close` anywhere it likes.
            "tree.close" => self.close_selected()?,
            "view.which_key" => {
                // Before the toggle, because closing the panel counts as having
                // seen it just as much as opening it does.
                self.help_seen = true;
                self.toggle_overlay(was_open, Overlay::WhichKey);
            }
            "view.event_log" => self.toggle_overlay(was_open, Overlay::EventLog),
            "view.dashboard" => {
                if matches!(was_open, Some(Overlay::Dashboard(_))) {
                    self.close_overlay();
                } else {
                    let picker = self.table().picker(self.dashboard_cols());
                    self.router.set_capture(true);
                    self.overlay = Some(Overlay::Dashboard(picker));
                    self.pending.clear();
                    self.clear_note();
                }
            }
            // A default binding, so it gets a sentence rather than its action
            // name: "view.transcript is not wired into the attach loop" was
            // the code talking about itself. Why it cannot be drawn yet is in
            // SPEC.md, under the event log.
            "view.transcript" => self.note(
                "an agent's recorded turn cannot be shown here yet: the daemon does not \
                 serve transcripts"
                    .to_owned(),
            ),
            // A user's own binding to an action this loop has no use for. The
            // action is named, because the user wrote it in their keymap.
            other => self.note(format!("{other} does nothing in the attach view")),
        }
        Ok(())
    }

    /// The rows copy mode's cursor moves over: whatever the view pane is
    /// drawing, tied to the absolute line its first row is.
    ///
    /// One accessor, so the window the cursor is resolved against, the window
    /// the highlight is drawn in and the window a search reads are the same
    /// window by construction. `None` when there is no view pane or nothing
    /// has been sent for it.
    fn copy_window(&self) -> Option<copy::Window<'_>> {
        let m = self.bench.view_pane().and_then(|p| self.mirror.get(p))?;
        if !m.is_primed() {
            return None;
        }
        Some(copy::Window::new(m.visible_grid(), m.visible_top_line(), m.visible_rows()))
    }

    /// Put copy mode's cursor where the user is looking.
    ///
    /// Idempotent, because every mode change into the group that reads history
    /// passes through here and `v` must not move the cursor it is anchoring a
    /// selection at. On the live viewport it starts at the shell's own cursor,
    /// which is where the eye already is; on a window it starts at the top row,
    /// because the shell's cursor is not on the screen at all.
    fn enter_copy(&mut self) {
        if self.copy_cursor.is_some() {
            return;
        }
        let Some(m) = self.bench.view_pane().and_then(|p| self.mirror.get(p)) else { return };
        let at = if m.is_scrolled() {
            copy::Cursor::new(m.visible_top_line(), 0)
        } else {
            let c = m.grid().cursor();
            copy::Cursor::new(m.visible_top_line() + i64::from(c.pos.row), c.pos.col)
        };
        self.copy_cursor = Some(at);
    }

    /// Leave copy mode: the cursor, the selection and any search go with it.
    ///
    /// All four in one place because they are one state. A cursor without a
    /// mode would be a block sitting in a live pane that nothing moves, a
    /// highlight without a cursor would be a selection nothing extends, and a
    /// scan without a mode would go on spending round trips on a search the
    /// user has walked away from.
    fn leave_copy(&mut self) -> Result<()> {
        self.copy_cursor = None;
        self.scan = None;
        if matches!(self.marked, Some(Marked::Keys(_))) {
            self.marked = None;
        }
        self.scroll_to_bottom()
    }

    /// One motion: move the cursor, extend what it is selecting, and bring the
    /// rows it landed on onto the screen.
    ///
    /// The order matters. The cursor moves first and absolutely, so the
    /// request that follows is for the window containing a line the cursor is
    /// *already* on — which is why a motion off the top of the window is an
    /// ordinary page-back rather than a refusal, and why the cursor is right
    /// the moment the rows arrive rather than being fixed up afterwards.
    fn motion(&mut self, m: Motion, count: u32) -> Result<()> {
        let Some(at) = ({
            self.enter_copy();
            self.copy_cursor
        }) else {
            self.note("copy mode has nothing to put a cursor in".to_owned());
            return Ok(());
        };
        let Some(next) = self.copy_window().map(|w| m.apply(at, w, count)) else {
            self.note("nothing has been sent for this pane yet".to_owned());
            return Ok(());
        };
        self.copy_cursor = Some(next);
        if let Some(Marked::Keys(v)) = self.marked.as_mut() {
            v.extend(next);
        }
        if m.is_page() {
            // The half-page keys keep moving the **view** by exactly half a
            // page, which is what they did before there was a cursor to move:
            // the cursor now comes along, but a cursor in the middle of the
            // window must not turn `<C-u>` into a key that sometimes scrolls
            // and sometimes does not.
            let half = i32::from(self.view_rows().div_ceil(2));
            let times = i32::try_from(count.clamp(1, 1_000)).unwrap_or(1);
            let lines = half.saturating_mul(times);
            let lines = if matches!(m, Motion::HalfPageUp) { -lines } else { lines };
            if !self.scroll(ScrollTarget::Lines(lines))? {
                self.pin_cursor();
            }
            return Ok(());
        }
        self.show_cursor_rows()
    }

    /// Ask for the window the cursor is in, if it is not in the one on hand.
    ///
    /// At most one request, and none at all for a motion inside the window —
    /// which is every motion but the one that walked off its edge. A request
    /// that could not be sent is answered by pulling the cursor back, because a
    /// cursor outside the window is a cursor waiting for rows and nothing would
    /// be coming.
    fn show_cursor_rows(&mut self) -> Result<()> {
        let Some(cur) = self.copy_cursor else { return Ok(()) };
        let Some((top, bottom, scrolled)) = self.copy_window().map(|w| {
            (
                w.top_line(),
                w.bottom_line(),
                self.bench.view_pane().is_some_and(|p| {
                    self.mirror.get(p).is_some_and(crate::mirror::PaneMirror::is_scrolled)
                }),
            )
        }) else {
            return Ok(());
        };
        // Below the window only means something while a window is up: on the
        // live viewport there is nothing below, so a `j` at the bottom would
        // otherwise cost a round trip per keystroke.
        let want = if cur.line < top {
            Some(-i32::try_from(top - cur.line).unwrap_or(i32::MAX))
        } else if cur.line > bottom && scrolled {
            Some(i32::try_from(cur.line - bottom).unwrap_or(i32::MAX))
        } else {
            None
        };
        let Some(by) = want else { return Ok(()) };
        if !self.scroll(ScrollTarget::Lines(by))? {
            self.pin_cursor();
        }
        Ok(())
    }

    /// Mark the cursor for re-pinning to whichever end of the window arrives.
    ///
    /// `g g` and `G` ask the daemon how far back there is to go, so the line
    /// they land on is not knowable here. The cursor is pointed at the far end
    /// of the history in the direction asked for and [`Self::pin_cursor`] pulls
    /// it onto the rows that come back — which also makes `g g` the way out of
    /// a frame that slipped behind a dropped delta.
    fn pin_cursor_to(&mut self, toward: Toward) {
        self.enter_copy();
        if let Some(cur) = self.copy_cursor.as_mut() {
            cur.line = match toward {
                Toward::Older => i64::MIN / 2,
                Toward::Newer => i64::MAX / 2,
            };
            cur.col = 0;
        }
    }

    /// Pull the cursor onto the rows that are actually on hand.
    ///
    /// Called after a window lands. Clamping here rather than in the motion is
    /// what lets a motion name a line the client has not got: the request is
    /// the answer, and this is where the answer arrives.
    fn pin_cursor(&mut self) {
        let Some(cur) = self.copy_cursor else { return };
        if let Some(next) = self.copy_window().map(|w| w.clamp(cur))
            && next != cur
        {
            self.copy_cursor = Some(next);
            if let Some(Marked::Keys(v)) = self.marked.as_mut() {
                v.extend(next);
            }
            self.needs_paint = true;
        }
    }

    /// `/` and `?`: ask for a pattern, in the one line editor there is.
    ///
    /// The prompt carries the direction as its [`Intent`], so the key that
    /// opened the box is still known when the line comes back — which is what
    /// makes this one call rather than a direction remembered in a field
    /// beside an overlay that already has somewhere to put it. `<Esc>` on the
    /// prompt abandons it and searches for nothing, because the prompt answers
    /// `<Esc>` itself; see [`crate::prompt`].
    fn begin_search(&mut self, toward: Toward) {
        let caption = match toward {
            Toward::Older => "search back through this pane's history",
            Toward::Newer => "search forward towards the live screen",
        };
        self.open_prompt(
            Prompt::new(caption).with_hint("<CR> searches · n and N repeat it · <Esc> abandons"),
            Intent::Search(toward),
        );
    }

    /// Start a search for `pattern`. **The seam the prompt feeds.**
    ///
    /// Public because it is the whole of the wiring between a finished line and
    /// a search: everything after it — the first window, the walk back through
    /// the history, the cursor landing on the match — needs no further
    /// decisions from the thing that read the line.
    pub fn submit_search(&mut self, pattern: &str, toward: Toward) -> Result<()> {
        if pattern.is_empty() {
            self.note("an empty pattern matches nothing".to_owned());
            return Ok(());
        }
        self.pattern = Some((pattern.to_owned(), toward));
        self.start_scan(toward)
    }

    /// `n` and `N`: the last pattern again, the same way or the other way.
    fn repeat_search(&mut self, flip: bool) -> Result<()> {
        let Some((pattern, toward)) = self.pattern.clone() else {
            self.note("there is no pattern to repeat; / and ? are waiting on a prompt overlay");
            return Ok(());
        };
        let toward = if flip { toward.flip() } else { toward };
        self.pattern = Some((pattern, toward));
        self.start_scan(toward)
    }

    /// Look in the window on hand, and ask for the next one if it is not there.
    fn start_scan(&mut self, toward: Toward) -> Result<()> {
        let Some((pattern, _)) = self.pattern.clone() else { return Ok(()) };
        self.enter_copy();
        let from = self.copy_cursor.unwrap_or(copy::Cursor::new(0, 0));
        self.scan = Some(copy::Scan::new(pattern, toward, from));
        self.advance_scan()
    }

    /// Feed the window on hand to the search in flight.
    ///
    /// One window per call and one request per window: the cap on what a
    /// snapshot may carry is the thing that keeps a page-up from costing the
    /// history, so a search respects it by asking many times rather than by
    /// asking for more.
    fn advance_scan(&mut self) -> Result<()> {
        let Some(mut scan) = self.scan.take() else { return Ok(()) };
        let Some(step) = self.copy_window().map(|w| scan.feed(w)) else { return Ok(()) };
        self.needs_paint = true;
        match step {
            copy::Step::Found(at) => {
                self.copy_cursor = Some(at);
                if let Some(Marked::Keys(v)) = self.marked.as_mut() {
                    v.extend(at);
                }
                self.note(format!("{} — line {}", scan.pattern(), at.line));
                self.show_cursor_rows()
            }
            copy::Step::Continue { top } => {
                self.scan = Some(scan);
                if self.scroll(ScrollTarget::Row(top))? {
                    return Ok(());
                }
                // Nothing went out, so no window is coming and the scan would
                // wait for one forever.
                self.scan = None;
                Ok(())
            }
            copy::Step::Exhausted { windows } => {
                self.note(format!(
                    "{} not found in {windows} window{} of history",
                    scan.pattern(),
                    if windows == 1 { "" } else { "s" }
                ));
                Ok(())
            }
        }
    }

    /// Bring every scrolled view back up to date, or end it.
    ///
    /// Two cases, and the second is the one that is easy to miss. A pane that
    /// **printed** underneath a window staled it: the rows above the viewport
    /// did not change, but the ones that were still live when the window was
    /// served have, so the window is asked for again rather than drawn on.
    /// That is at most one request per scrolled pane per frame, and nothing at
    /// all when nobody is scrolled.
    ///
    /// A pane that has gone to the **alternate screen** ends the scroll
    /// outright, on both sides. `Grid::scroll_up` archives nothing while a
    /// full-screen program draws, so the daemon refuses to serve history for
    /// such a pane — and a client that kept drawing its window would be showing
    /// the shell's old output over a running editor, forever, with an error on
    /// the status row for company. Checked for every scrolled pane rather than
    /// only the staled ones, because a dropped delta is resynced with a
    /// viewport snapshot and would not have staled the window.
    fn refresh_scrolled(&mut self) -> Result<()> {
        let stale = self.mirror.needing_scroll_refresh();
        let scrolled: Vec<(artm_core::PaneId, bool)> = self
            .mirror
            .iter()
            .filter(|(_, m)| m.is_scrolled())
            .map(|(id, m)| (id, m.grid().modes().contains(artm_grid::ModeFlags::ALT_SCREEN)))
            .collect();
        for (pane, alt) in scrolled {
            if alt {
                self.mirror.to_bottom(pane);
                self.note("a full-screen program started here, so the view is live again");
                self.needs_paint = true;
            } else if !stale.contains(&pane) {
                continue;
            }
            // A refresh already out is not asked for again: the stale window
            // is re-marked by every delta, and every delta used to send one.
            if !alt && !self.owed.ask_refresh(pane) {
                continue;
            }
            let to = if alt { ScrollTarget::Bottom } else { ScrollTarget::Lines(0) };
            self.client.request(&ClientMsg::Scroll { pane, to })?;
        }
        Ok(())
    }

    /// How many rows the view pane has, for a scroll measured in pages.
    ///
    /// The mirror's own geometry rather than the workbench's arithmetic,
    /// because the daemon laid the pane out and the mirror holds what the
    /// daemon said. Twenty-four is the fallback for a pane nothing has sized
    /// yet, which is the same number every other unsized terminal uses.
    fn view_rows(&self) -> u16 {
        self.bench
            .view_pane()
            .and_then(|p| self.mirror.get(p))
            .map_or(24, |m| m.grid().size().rows)
            .max(1)
    }

    /// Ask the daemon to move this client's view of the shown pane.
    ///
    /// The position is the daemon's, per client and per pane, so this sends a
    /// target and not a row: two clients on one session scroll independently
    /// and neither of them can move the other's screen. The answer is a
    /// snapshot the mirror routes by the sign of its region.
    ///
    /// Returning to the bottom is special only in that the mirror is told
    /// locally as well — the reply is a viewport snapshot, which is also what a
    /// resync carries, so the decision cannot be read back off the wire.
    ///
    /// **The bool says whether anything went out**, which copy mode needs and
    /// the view alone did not: a cursor is allowed to be outside the window
    /// only while it waits for the rows it asked for, so a request that was
    /// never sent has to be answered locally by pulling the cursor back onto
    /// the rows there are. Without it a `k` at the top of a daemon that serves
    /// no scrollback would strand the cursor above every window forever.
    fn scroll(&mut self, to: ScrollTarget) -> Result<bool> {
        let Some(pane) = self.bench.view_pane() else {
            self.note("there is no pane here to scroll".to_owned());
            return Ok(false);
        };
        if !self.agreed(artm_proto::Features::SCROLLBACK) {
            self.note("this daemon does not serve scrollback".to_owned());
            return Ok(false);
        }
        if matches!(to, ScrollTarget::Bottom) {
            self.mirror.to_bottom(pane);
        } else {
            // The window that answers this is wanted; one that answered an
            // earlier scroll, after the user went back to the bottom, is not.
            self.mirror.want_window(pane);
        }
        self.client.request(&ClientMsg::Scroll { pane, to })?;
        Ok(true)
    }

    /// Put every scrolled pane back on the live viewport.
    ///
    /// Every pane and not just the shown one: the view can be re-bound to
    /// another pane while this one is scrolled, and a pane left scrolled back
    /// would be showing the past the next time the user looked at it with no
    /// mode on the status row to explain why.
    fn scroll_to_bottom(&mut self) -> Result<()> {
        // A pane whose first window is still in flight is not scrolled *yet*,
        // but it wants that window, and the window must not land after the
        // user has asked for the bottom.
        let scrolled: Vec<_> = self
            .mirror
            .iter()
            .filter(|(_, m)| m.is_scrolled() || m.wants_window())
            .map(|(id, _)| id)
            .collect();
        for pane in scrolled {
            self.mirror.to_bottom(pane);
            if self.agreed(artm_proto::Features::SCROLLBACK) {
                self.client.request(&ClientMsg::Scroll { pane, to: ScrollTarget::Bottom })?;
            }
        }
        Ok(())
    }

    /// This session's windows in tab order.
    ///
    /// [`crate::status::window_order`] does the ordering and holds the
    /// argument for why id order is tab order. One function, because the
    /// status row's `tabs 1 [2] 3` and the sidebar's tab rows are two pictures
    /// of one fact and must not be able to disagree about which tab is third.
    fn window_order(&self) -> Vec<WindowId> {
        crate::status::window_order(&self.panes)
    }

    /// Ask the daemon for a window change, if this connection has the bit.
    ///
    /// [`Self::layout_target`] answers with the window *and* a pane, because
    /// every other layout op acts on one; a window op needs only the window,
    /// and the pane is dropped here rather than a second target function being
    /// written to avoid naming it.
    fn window_op(&mut self, op: LayoutOp) -> Result<()> {
        if !self.agreed(artm_proto::Features::TABS) {
            self.note("this daemon does not serve tabs".to_owned());
            return Ok(());
        }
        let Some((window, _)) = self.layout_target() else { return Ok(()) };
        self.client.request(&ClientMsg::SetLayout { window, op })
    }

    /// `n` and `N`: through the inbox, and back.
    ///
    /// The product's central gesture. `n` goes to the oldest thing in the
    /// inbox — or, from an item still in it, to the one after — across every
    /// project ([`crate::status::Roster::inbox`] says what the order is and
    /// why). `N` goes back to where the last `n` came from, which may be a
    /// finish that has left the inbox since you looked at it; with nowhere to
    /// go back to it goes to the newest item, the far end of the queue.
    ///
    /// What it moves is the *cursor* — one selection, one answer — and focus
    /// goes to the view because what you came to do is answer it.
    fn jump_awaiting(&mut self, backwards: bool) -> Result<()> {
        let from = self.tree.selected_agent();
        let next = if backwards {
            let mut back = None;
            while let Some(run) = self.trail.pop() {
                if self.roster.get(run).is_some() && Some(run) != from {
                    back = Some(run);
                    break;
                }
            }
            back.or_else(|| self.roster.inbox().last().copied())
        } else {
            self.roster.inbox_next(from)
        };
        let Some(run) = next else {
            self.note(if backwards {
                "n has not taken you anywhere to come back from, and nothing is waiting on you"
                    .to_owned()
            } else {
                "nothing is waiting on you".to_owned()
            });
            return Ok(());
        };
        if Some(run) == from {
            self.note("this is the only thing waiting on you".to_owned());
            return Ok(());
        }
        if !backwards && let Some(from) = from {
            self.trail.push(from);
            // A bound, not a feature: nobody walks back a hundred steps.
            if self.trail.len() > TRAIL_MAX {
                self.trail.remove(0);
            }
        }
        self.go_to_run(run)
    }

    /// Put the cursor and the view on `run`, attaching to its project first
    /// when that is not this one.
    ///
    /// **The one gesture that crosses projects on its own**, and it does
    /// because the user asked for exactly that: an inbox across every project
    /// whose next item is a keypress away, wherever it is. Only panes of the
    /// attached session can be mirrored, so an agent elsewhere means an
    /// `Attach` — which re-sends a size to that session, the cost requirement
    /// 4 of "The panes" names — and the cursor lands on the agent when the
    /// reply is adopted ([`Self::land_on`]). Until then the view says which
    /// agent it is on, as it does for any agent in another project.
    fn go_to_run(&mut self, run: RunId) -> Result<()> {
        self.placing = false;
        self.tree.select_agent(run);
        let elsewhere = self
            .roster
            .get(run)
            .and_then(|e| e.session)
            .filter(|s| self.session.is_some_and(|here| here != *s));
        if let Some(session) = elsewhere {
            self.land_on = Some((session, run, true));
            self.note(format!("to {} in {}", self.run_name(run), self.project_name(session)));
            self.send_attach(session)?;
        }
        self.follow_selection();
        self.bench.focus_role(PaneRole::View);
        Ok(())
    }

    /// Put the cursor on the next agent that has changed something.
    ///
    /// `<C-Space> n`'s sibling, and the same movement exactly: one cursor, the
    /// view follows it, focus goes to the view. The difference is only which
    /// question orders the list, and that is on purpose — a second way of
    /// moving a cursor would be a second thing to learn about a sidebar that
    /// has one.
    ///
    /// What it says when it finds nothing is three different sentences,
    /// because three different things are wrong and only one of them is "there
    /// is nothing to see". An agent working in the session's own folder has no
    /// worktree at all, which is the common case today and not a failure; a
    /// worktree nobody has sampled is an unknown, not a clean tree; and a
    /// sampled, clean set of worktrees is genuinely nothing to go to.
    fn jump_changed(&mut self, backwards: bool) {
        let from = self.tree.selected_agent();
        let next =
            if backwards { self.roster.prev_changed(from) } else { self.roster.next_changed(from) };
        match next {
            Some(run) => {
                self.placing = false;
                self.tree.select_agent(run);
                self.follow_selection();
                self.bench.focus_role(PaneRole::View);
            }
            None if !self.roster.any_worktree() => {
                self.note(
                    "no agent is working in a worktree; \
                             `artm agent spawn <harness> --branch <branch>` makes one"
                        .to_owned(),
                );
            }
            None if !self.roster.any_changes_known() => {
                self.note(if self.agreed(artm_proto::Features::WORKTREE_CHANGES) {
                    "no worktree has been looked at yet".to_owned()
                } else {
                    "this daemon does not report worktree changes".to_owned()
                });
            }
            None => self.note("nothing has changed in any worktree".to_owned()),
        }
    }

    /// Move the sidebar's cursor, and point the view at what it lands on.
    fn move_cursor(&mut self, delta: i32) {
        self.placing = false;
        // Taken out first so the view can borrow the rest of `self`: the one
        // constructor, [`Self::tree_view`], rather than a copy of it here.
        let mut tree = std::mem::take(&mut self.tree);
        tree.move_by(&self.tree_view(), delta);
        self.tree = tree;
        self.follow_selection();
        self.attach_to_cursor_project();
    }

    /// The cursor walked onto an agent of another project: go there.
    ///
    /// Only an attached session's panes can be mirrored, so an agent
    /// elsewhere used to show a sentence naming `<CR>` -- a row you could stand
    /// on and do nothing from. Now standing on it attaches, and the cursor
    /// stays where it is: the focus does not move, so the next `j`/`k` keeps
    /// walking. The cost requirement 4 of "The panes" names -- an `Attach`
    /// re-sends a size to that session -- is paid per project crossed.
    fn attach_to_cursor_project(&mut self) {
        let Some(run) = self.tree.selected_agent() else { return };
        let Some(session) = self
            .roster
            .get(run)
            .and_then(|e| e.session)
            .filter(|s| self.session.is_some_and(|here| here != *s))
        else {
            return;
        };
        self.land_on = Some((session, run, false));
        if let Err(e) = self.send_attach(session) {
            self.note(format!("could not switch to {}: {e}", self.project_name(session)));
        }
    }

    /// The window and the pane a layout change applies to.
    ///
    /// Two facts and no guesses, which is the stance the lease takes for the
    /// same reason. The **window** is `SessionSnapshot::active_window`, kept
    /// by [`Self::adopt`] out of the last `Attached`: `set_layout` looks the id
    /// up and refuses one it does not hold, and nothing else on the wire says
    /// which window a session is showing. The **pane** is the one the view is
    /// on, because that is the pane the user is looking at and the one the
    /// sidebar's cursor names; the session's own focused pane is the fallback
    /// for a cursor parked on a project, and the window's first pane is the
    /// fallback under that.
    ///
    /// A candidate survives only if this client's own pane set agrees that it
    /// is in the active window — splitting a pane of some other window would be
    /// a layout change nobody is looking at — and the daemon's answer is still
    /// authoritative, because the pane set here is as old as the last snapshot.
    ///
    /// `None` leaves a sentence on the status row rather than sending
    /// something addressed to nothing, which is what the rest of this loop does
    /// with a key it cannot serve.
    fn layout_target(&mut self) -> Option<(WindowId, artm_core::PaneId)> {
        let Some(window) = self.active_window else {
            self.note("this client is not attached to a session".to_owned());
            return None;
        };
        let here = |id: artm_core::PaneId, panes: &[PaneSummary]| {
            panes.iter().any(|p| p.id == id && p.window == window)
        };
        let candidate = self
            .bench
            .view_pane()
            .filter(|id| here(*id, &self.panes))
            .or_else(|| self.session_focus.filter(|id| here(*id, &self.panes)))
            .or_else(|| self.panes.iter().find(|p| p.window == window).map(|p| p.id));
        match candidate {
            Some(pane) => Some((window, pane)),
            None => {
                self.note(format!("window {window} has no pane to act on"));
                None
            }
        }
    }

    /// `<C-w>` plus a direction, when the focus is in the view: move a divider
    /// inside the session.
    ///
    /// The sign convention is vim's, because the keymap is vim's: `<C-w> +`
    /// (`pane.resize_up`) makes the focused pane **taller**, `-` shorter, `>`
    /// wider and `<` narrower. The daemon's own rule is that a pane grows when
    /// the direction and the sign agree ([`LayoutOp::Resize`]), so "taller" is
    /// `Down` with a positive delta rather than `Up` — the key names the
    /// change the user wants, not the edge that moves, and translating between
    /// the two here is cheaper than a second convention on the wire.
    fn resize_session(&mut self, dir: Dir, delta: i16) -> Result<()> {
        let Some((window, pane)) = self.layout_target() else { return Ok(()) };
        let n = delta.max(1);
        let (dir, delta) = match dir {
            Dir::Up => (Dir::Down, n),
            Dir::Down => (Dir::Down, -n),
            Dir::Right => (Dir::Right, n),
            Dir::Left => (Dir::Right, -n),
        };
        self.client
            .request(&ClientMsg::SetLayout { window, op: LayoutOp::Resize { pane, dir, delta } })
    }

    /// Attach to the project the cursor is in.
    ///
    /// The deliberate half of selection. Moving the cursor across projects is
    /// free and changes nothing, because attaching re-sends a size and the
    /// daemon applies it to the whole session — so a cursor that reattached as
    /// it passed would reflow every other client's geometry on the way. `<CR>`
    /// is the key that means you meant it.
    fn attach_selected(&mut self) -> Result<()> {
        // A **tab** row commits to the tab, not to the project it is under:
        // `<CR>` means "go to what the cursor is on", and the cursor is on a
        // window. The project is already the attached one — a tab row is only
        // ever drawn under it — so attaching would be the no-op branch of
        // `attach_to` and the key would look dead.
        //
        // The active window is the **session's** and not this client's
        // (`artmd/SPEC.md` § "Tabs: whose window is active"), so this moves
        // every attached client's screen. That is the documented trade and the
        // same one `<Tab>` already makes; the cursor-follow on the next
        // `Attached` whose `active_window` differs does the rest.
        if let Some(window) = self.tree.selected_tab() {
            if !self.agreed(artm_proto::Features::TABS) {
                self.note("this daemon does not serve tabs".to_owned());
                return Ok(());
            }
            return self
                .client
                .request(&ClientMsg::SetLayout { window, op: LayoutOp::SelectWindow });
        }
        let Some(session) = self.tree.selected_project(&self.tree_view()) else {
            self.note("the cursor is not on a project".to_owned());
            return Ok(());
        };
        self.attach_to(session)
    }

    /// `<CR>`: enter the thing the cursor is on, or the view you are in.
    ///
    /// Four answers, and each is "go there" for the kind of thing it is:
    ///
    /// - **the view already has focus** — you are in it, so the only remaining
    ///   sense of "enter" is to start typing: back to insert mode. This is the
    ///   half the dead `mode.insert` binding was reaching for.
    /// - **a project** — attach to it, which is [`Self::attach_to`] and the one
    ///   gesture here that costs something, since attaching re-sends a size the
    ///   daemon applies to the whole session.
    /// - **a tab** — make it the session's active window.
    /// - **an agent or a shell** — focus the view, which is already bound to
    ///   whatever the cursor is on, and return to insert so the next keystroke
    ///   reaches it. Two things in one gesture, which is the point: answering an
    ///   agent is looking at it *and* typing to it.
    fn enter_selected(&mut self) -> Result<()> {
        if self.bench.focus() != PaneRole::Tree {
            self.router.set_mode(Mode::Insert);
            self.clear_note();
            return Ok(());
        }
        match self.tree.cursor() {
            // **Insert only where the view gets the focus**, which is the rule
            // the agent rows follow: `attach_to` focuses the view at once for
            // the session already showing, and the keys after `<CR>` are typing
            // there. Another session's layout has not arrived yet, the sidebar
            // keeps the focus until it does, and insert mode in the sidebar is
            // what `leave_insert_for_the_sidebar` exists to undo.
            Some(crate::tree::Node::Project(_)) | Some(crate::tree::Node::Tab(_)) => {
                self.attach_selected()?;
                if self.bench.focus() == PaneRole::View {
                    self.router.set_mode(Mode::Insert);
                    self.clear_note();
                }
                Ok(())
            }
            Some(crate::tree::Node::Agent(_)) | Some(crate::tree::Node::Terminal(_)) => {
                self.bench.focus_role(PaneRole::View);
                self.router.set_mode(Mode::Insert);
                self.clear_note();
                Ok(())
            }
            // `Elsewhere` is a group header and nothing else; there is no
            // "there" to go to, and saying so beats focusing the view and
            // leaving the user typing into a pane they did not choose.
            Some(crate::tree::Node::Elsewhere) | None => {
                self.note("nothing is selected; j and k move the cursor".to_owned());
                Ok(())
            }
        }
    }

    /// Move this client to `session`.
    ///
    /// Shared by the `<CR>` on a project and by the session picker, because
    /// they are the same gesture reached two ways and the size arithmetic must
    /// not be written twice.
    fn attach_to(&mut self, session: SessionId) -> Result<()> {
        if Some(session) == self.session {
            // Already here: make the gesture mean the other obvious thing
            // rather than nothing, and show what the cursor is on.
            self.bench.focus_role(PaneRole::View);
            return Ok(());
        }
        self.place_next = true;
        self.send_attach(session)
    }

    /// Ask to be attached to `session`, whatever this client is showing.
    ///
    /// Separate from [`Self::attach_to`] because of one case: a session this
    /// client has just created has already been *adopted* from the daemon's
    /// reply, so `attach_to` would decide it is already there and send nothing
    /// — and the daemon would go on sending frames for the previous session.
    fn send_attach(&mut self, session: SessionId) -> Result<()> {
        let size = self.bench.view_size(self.screen)?;
        let caps = crate::client::caps_from(size, self.caps);
        self.sent = Some(size);
        self.owed.attaching(session);
        self.client.request(&ClientMsg::Attach { session: Some(session), caps, passthrough: false })
    }

    /// `g`, and `G` once its branch is typed: choose a harness or a preset,
    /// then say what it is for.
    ///
    /// Each row shows the option values it would start with. `<CR>` goes
    /// straight to the task line with them; `<Tab>` opens a form to change
    /// them for this one run first. The picker is skipped when there is only
    /// one harness, no preset and nothing to change, and it opens on the row
    /// picked last. Nothing is sent until the task line is finished, and
    /// `<Esc>` at any step sends nothing at all.
    fn begin_spawn(&mut self, branch: Option<String>) {
        if self.session.is_none() {
            self.note("this client is not attached to a session".to_owned());
            return;
        }
        let choices: Vec<Choice> = (0..self.harnesses.len())
            .map(Choice::Harness)
            .chain((0..self.presets.len()).map(Choice::Preset))
            .collect();
        if choices.is_empty() {
            self.note(NO_HARNESS.to_owned());
            return;
        }
        if let [only @ Choice::Harness(0)] = choices[..]
            && self.options_of(&self.harnesses[0]).is_empty()
        {
            if let Some(plan) = self.spawn_plan(only, branch) {
                self.ask_task(plan);
            }
            return;
        }
        let plans: Vec<(Choice, SpawnPlan)> =
            choices.into_iter().filter_map(|c| self.spawn_plan(c, None).map(|p| (c, p))).collect();
        let name_w = plans.iter().map(|(_, p)| crate::paint::width_of(&p.row)).max().unwrap_or(0);
        let rows = plans
            .iter()
            .map(|(choice, plan)| {
                let values = values_of(&plan.options);
                let mut label = if values.is_empty() {
                    plan.row.clone()
                } else {
                    format!("{:<name_w$}  {values}", plan.row)
                };
                if self.taskless.contains(&plan.harness) {
                    label.push_str(" \u{b7} can't take a task");
                }
                crate::picker::Row::new(label, *choice)
            })
            .collect();
        let caption = match &branch {
            Some(b) => format!("start an agent on {b}"),
            None => "start an agent".to_owned(),
        };
        let mut picker =
            Picker::new(caption, rows).entering("asks for its task").tabbing("changes options");
        if let Some((choice, _)) =
            self.last_harness.as_ref().and_then(|last| plans.iter().find(|(_, p)| p.row == *last))
        {
            picker = picker.starting_at(*choice);
        }
        self.spawn_branch = branch;
        self.open_picker(picker);
    }

    /// The options a harness declares, as the client knows them.
    fn options_of(&self, harness: &str) -> &[SpawnOption] {
        self.spawn_options.get(harness).map_or(&[], Vec::as_slice)
    }

    /// The option values a harness gets when nothing is chosen: what a daemon
    /// applies by itself, and so what an older one can still be asked for.
    fn defaults_of(&self, harness: &str) -> Vec<(String, String)> {
        self.options_of(harness)
            .iter()
            .filter_map(|o| o.default.clone().map(|d| (o.name.clone(), d)))
            .collect()
    }

    /// What a picker row starts: a harness with its defaults, or a preset's
    /// harness with the preset's values over them. Resolved here, so the
    /// daemon is only ever sent a harness and values.
    fn spawn_plan(&self, choice: Choice, branch: Option<String>) -> Option<SpawnPlan> {
        let (row, harness, chosen) = match choice {
            Choice::Harness(i) => {
                let name = self.harnesses.get(i)?;
                (name.clone(), name.clone(), None)
            }
            Choice::Preset(i) => {
                let preset = self.presets.get(i)?;
                (preset.name.clone(), preset.harness.clone(), Some(&preset.options))
            }
            Choice::Agent(_) | Choice::Session(_) => return None,
        };
        let mut options: std::collections::BTreeMap<String, String> =
            self.defaults_of(&harness).into_iter().collect();
        if let Some(chosen) = chosen {
            options.extend(chosen.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        Some(SpawnPlan { row, harness, branch, options: options.into_iter().collect() })
    }

    /// `<Tab>` on a spawn picker's row: a form with a row per option of its
    /// harness, prefilled with what the row would start with.
    fn edit_spawn(&mut self, choice: Choice) {
        let branch = self.spawn_branch.take();
        let Some(plan) = self.spawn_plan(choice, branch) else {
            self.note("that harness is no longer configured".to_owned());
            return;
        };
        let fields = self
            .options_of(&plan.harness)
            .iter()
            .map(|o| {
                let value =
                    plan.options.iter().find(|(k, _)| *k == o.name).map(|(_, v)| v.as_str());
                crate::form::Field::new(&o.name, &o.choices, o.default.is_some(), value)
            })
            .collect();
        let form = crate::form::Form::new(format!("options for {}", plan.row), fields);
        self.router.set_capture(true);
        self.overlay = Some(Overlay::Form { form, plan });
        self.pending.clear();
        self.clear_note();
        self.needs_paint = true;
    }

    /// The task line for a spawn that has been chosen -- or, for a harness
    /// that cannot take a task, the spawn itself: asking for a task it would
    /// have to be refused is a question with no good answer.
    fn ask_task(&mut self, plan: SpawnPlan) {
        if self.taskless.contains(&plan.harness) {
            if let Err(e) = self.send_spawn(plan, None) {
                self.note(format!("the agent was not started: {e}"));
            }
            return;
        }
        let values = values_of(&plan.options);
        let caption = if values.is_empty() {
            format!("task for {}", plan.row)
        } else {
            format!("task for {} \u{b7} {values}", plan.row)
        };
        self.open_prompt(
            Prompt::new(caption).with_hint(
                "<CR> starts it in the background · empty starts it with no task · <Esc> abandons",
            ),
            Intent::SpawnTask(plan),
        );
    }

    /// Ask the daemon for one harness, with or without a task, and say so.
    ///
    /// With `SPAWN_OPTIONS` the whole resolved set of values rides
    /// [`ClientMsg::SpawnWith`]. Without it, the older spawns go only when
    /// the values are the harness's defaults, which that daemon applies by
    /// itself; anything else is refused here rather than silently dropped.
    ///
    /// The view and the sidebar's cursor stay where they are: the agent
    /// arrives through the event stream as a new row, and the toast is what
    /// says it went into the background. The new pane is not focused either,
    /// which is what [`ClientMsg::SpawnHarness`] means by "into the
    /// background".
    fn send_spawn(&mut self, plan: SpawnPlan, task: Option<&str>) -> Result<bool> {
        let Some(session) = self.session else {
            self.note("this client is not attached to a session".to_owned());
            return Ok(false);
        };
        if !self.agreed(artm_proto::Features::HARNESS_SPAWN) {
            self.note("this daemon does not serve harness spawning".to_owned());
            return Ok(false);
        }
        let SpawnPlan { row, harness, branch, options } = plan;
        let with_options = self.agreed(artm_proto::Features::SPAWN_OPTIONS);
        if !with_options && options != self.defaults_of(&harness) {
            self.note(format!(
                "this daemon cannot start {harness} with chosen options; pick {harness} itself to \
                 start it with its defaults"
            ));
            return Ok(false);
        }
        if !with_options && task.is_some() && !self.agreed(artm_proto::Features::SPAWN_TASK) {
            // Refused rather than started without it, and never typed into
            // the pane: that would be keystrokes into a program nobody has
            // seen start.
            self.note(format!(
                "this daemon cannot hand {harness} a task; start it with an empty task line and \
                 tell it in its pane"
            ));
            return Ok(false);
        }
        let label = task.and_then(artm_config::label_from_task).unwrap_or_else(|| row.clone());
        self.note(match &branch {
            Some(b) => format!("started {label} on {b} (background)"),
            None => format!("started {label} (background)"),
        });
        self.last_harness = Some(row);
        let msg = match task {
            _ if with_options => ClientMsg::SpawnWith {
                session,
                harness,
                label: None,
                branch,
                task: task.map(ToOwned::to_owned),
                options,
            },
            Some(task) => ClientMsg::SpawnHarnessTask {
                session,
                harness,
                label: None,
                branch,
                task: task.to_owned(),
            },
            None => ClientMsg::SpawnHarness { session, harness, label: None, branch },
        };
        self.client.request(&msg)?;
        Ok(true)
    }

    /// `d` in the sidebar: close whatever the cursor is on.
    ///
    /// The cursor can be on exactly four kinds of thing, and each of them has
    /// one honest ending:
    ///
    /// - a **project** is a session, and `KillSession` ends it along with every
    ///   agent and every shell under it;
    /// - a **tab** is a window, and `LayoutOp::CloseWindow` ends it along with
    ///   every pane in it;
    /// - an **agent** is a run, and `RunAction::Kill` ends it — while it is
    ///   alive; one that has ended closes its pane instead (see
    ///   [`Self::close_ended_agent`]);
    /// - a **shell** is a pane, and `LayoutOp::Close` closes it — the pane
    ///   under the *cursor*.
    ///
    /// Nothing is sent from here when the thing is **alive**: see
    /// [`Self::liveness`] for what that means per kind, and [`Doom`] for what
    /// is held while the question is up. A dead thing closes with no question,
    /// because a confirmation on a finished agent is the friction that teaches
    /// people to answer yes without reading.
    fn close_selected(&mut self) -> Result<()> {
        let Some(node) = self.tree.cursor() else {
            self.note("the cursor is not on anything to close".to_owned());
            return Ok(());
        };
        let (doom, what) = match node {
            crate::tree::Node::Project(session) => {
                (Doom::Project(session), self.describe_project(session))
            }
            crate::tree::Node::Tab(window) => {
                // The last window of a session is refused by the daemon
                // (`close_tab` refuses when there is one tab left), so this is
                // a **cannot** and not a confirm: a question whose yes cannot
                // be honoured is a question that should not be asked. The rule
                // is named instead, which is what this loop does with every
                // other impossible request.
                if self.window_order().len() <= 1 {
                    self.note(
                        "this is the session's only tab, and a session with no windows \
                                 is not a thing the daemon will make; Q kills the session"
                            .to_owned(),
                    );
                    return Ok(());
                }
                (Doom::Tab(window), self.describe_tab(window))
            }
            // An agent that has ended has nothing left to kill, so `d` closes
            // what is left of it instead: its pane, and with that its row.
            crate::tree::Node::Agent(run) if !self.agent_is_alive(run) => {
                return self.close_ended_agent(run);
            }
            crate::tree::Node::Agent(run) => (Doom::Agent(run), self.describe_agent(run)),
            crate::tree::Node::Terminal(pane) => {
                let Some(window) = self.panes.iter().find(|p| p.id == pane).map(|p| p.window)
                else {
                    self.note(format!("pane {pane} is not in this client's snapshot"));
                    return Ok(());
                };
                // **The session's only pane: `d` escalates to the project.**
                //
                // The daemon will not hold a session with no panes, so closing
                // this one cannot be served — and the refusal it earns says so
                // and then points at `Q`, which is a dead end wearing a
                // sentence. `d` on a row means "get rid of what this row stands
                // for", and when the row is the project's only content, getting
                // rid of it *is* ending the project. So ask that question
                // instead of refusing a smaller one.
                //
                // This asks even when the pane has exited, which is the one
                // place the dead-closes-without-a-question rule does not hold:
                // the rule is about the *consequence* matching the row, and
                // here the consequence is larger than the row. An exited shell
                // is cheap to lose; the project it is the last pane of is not.
                if self.panes.len() == 1 {
                    let Some(session) = self.session else {
                        self.note("this client is not attached to a project".to_owned());
                        return Ok(());
                    };
                    let project = self.project_name(session);
                    let question = format!(
                        "pane {pane} is {project}'s only pane, so closing it ends the project. \
                         Kill {project}?"
                    );
                    self.open_confirm(Confirm::new(question), Doom::Project(session));
                    return Ok(());
                }
                (Doom::Pane { window, pane }, self.describe_pane(pane))
            }
            crate::tree::Node::Elsewhere => {
                self.note("the elsewhere group is not a thing that can be closed".to_owned());
                return Ok(());
            }
        };
        match what {
            // Alive: ask, and send nothing yet.
            Some(question) => {
                self.open_confirm(Confirm::new(question), doom);
                Ok(())
            }
            // Dead: close it outright.
            None => self.doom(doom),
        }
    }

    /// `d` on an agent that has finished, failed or been killed.
    ///
    /// **Not a kill.** This used to send `RunAction::Kill` like any other
    /// agent, which on a run that was already over did nothing useful and one
    /// thing harmful: the daemon recorded it as killed, so `✗ typecheck` with
    /// `exit 2: tsc found 4 errors` under it became `⊘ typecheck` with no note,
    /// and the row stayed. What is left of an ended run is its pane, kept so
    /// its output can be read, and the row that leads to it — so closing it
    /// means closing that pane. The daemon keeps the run's record, and the
    /// roster drops the row when the snapshot without the pane arrives (see
    /// [`crate::status::Roster::forget_gone`]).
    ///
    /// No question, for the reason a dead pane gets none — except where the
    /// pane is the session's last, which ends the project and asks, exactly
    /// as `d` on that pane's shell row does.
    fn close_ended_agent(&mut self, run: RunId) -> Result<()> {
        let name = self.run_name(run);
        let entry = self.roster.get(run);
        let had = match entry.map(|e| e.state) {
            Some(TaskState::Failed) => "it had failed",
            Some(TaskState::Killed) => "it had been killed",
            _ => "it had finished",
        };
        let pane = entry.map(|e| e.pane);
        let session = entry.and_then(|e| e.session);
        if let Some(p) = pane.and_then(|pane| self.panes.iter().find(|p| p.id == pane)) {
            let (window, pane) = (p.window, p.id);
            if self.panes.len() == 1 {
                let Some(session) = self.session else { return Ok(()) };
                let project = self.project_name(session);
                let question = format!(
                    "{name}'s pane is {project}'s only pane, so closing it ends the project. \
                     Kill {project}?"
                );
                self.open_confirm(Confirm::new(question), Doom::Project(session));
                return Ok(());
            }
            self.note(format!("closed {name} ({had})"));
            return self
                .client
                .request(&ClientMsg::SetLayout { window, op: LayoutOp::Close { pane } });
        }
        // A project this client is not attached to: its panes are in no
        // snapshot here, and a layout request names a window of the attached
        // session only.
        if let Some(other) = session.filter(|s| Some(*s) != self.session) {
            self.note(format!(
                "{name} is in {}, whose panes this client cannot close; <CR> on the project \
                 attaches to it",
                self.project_name(other)
            ));
            return Ok(());
        }
        // Its pane is already gone, so the row is all there is to close.
        self.roster.forget(run);
        if self.last_run == Some(run) {
            self.last_run = None;
        }
        let mut tree = std::mem::take(&mut self.tree);
        tree.reconcile(&self.tree_view());
        self.tree = tree;
        self.needs_paint = true;
        self.note(format!("closed {name} ({had})"));
        Ok(())
    }

    /// Put a confirmation up and give it the keyboard.
    fn open_confirm(&mut self, confirm: Confirm, doom: Doom) {
        self.router.set_capture(true);
        self.overlay = Some(Overlay::Confirm { confirm, doom });
        self.pending.clear();
        self.clear_note();
        self.needs_paint = true;
    }

    /// Send what a confirmation confirmed, or what was dead enough not to need
    /// one.
    ///
    /// The one place any of these four messages leaves [`Self::close_selected`],
    /// so "nothing is sent until the answer is yes" is a property of the code's
    /// shape rather than of four handlers remembering it.
    fn doom(&mut self, doom: Doom) -> Result<()> {
        match doom {
            Doom::Project(session) => {
                self.note(format!("killing project {}", self.project_name(session)));
                self.client.request(&ClientMsg::KillSession { session })?;
                // **An exit only for this client's own project.** Killing the
                // project you are looking at leaves nothing to look at, so the
                // attachment ends; killing a *neighbouring* project from the
                // sidebar must not detach you from the one you are in, or `d`
                // would be a key that did two things.
                //
                // This is where `Q`'s exit moved to when `Q` started asking
                // first, and it is the same answer `d` on the attached
                // project's row now gets -- which is the point: one
                // consequence per thing destroyed, not one per key. The
                // daemon's `DetachedBecause { SessionKilled }` maps to this
                // same `Exit` (see `absorb_wire`), so a daemon that answers
                // before this client next paints agrees rather than competes.
                if self.session == Some(session) {
                    self.exit = Some(Exit::SessionKilled);
                }
                Ok(())
            }
            Doom::Tab(window) => {
                if !self.agreed(artm_proto::Features::TABS) {
                    // The bit is checked before the send, not after: postcard
                    // cannot skip a variant tag an old peer has never heard
                    // of, so sending one would corrupt the stream rather than
                    // be ignored. A sentence on the status row instead, and
                    // the attachment survives it.
                    self.note(
                        "this daemon does not serve tabs, so it has no window to \
                                 close; `d` on a shell closes its pane"
                            .to_owned(),
                    );
                    return Ok(());
                }
                self.note("closing a tab".to_owned());
                self.client.request(&ClientMsg::SetLayout { window, op: LayoutOp::CloseWindow })
            }
            Doom::Agent(run) => {
                self.last_run = Some(run);
                self.note(format!("killing {}", self.run_name(run)));
                self.client.request(&ClientMsg::RunControl { run, action: RunAction::Kill })
            }
            Doom::Pane { window, pane } => {
                if self.panes.len() == 1 {
                    // Refused here rather than at the daemon, because it
                    // would answer "`Close` did not apply to this layout",
                    // which names neither the reason nor the key that does
                    // what was meant.
                    self.note(format!(
                        "pane {pane} is this session's only one, and a session with no panes is \
                         not a thing the daemon will make; Q kills the session"
                    ));
                    return Ok(());
                }
                self.note(format!("closing pane {pane}"));
                self.client.request(&ClientMsg::SetLayout { window, op: LayoutOp::Close { pane } })
            }
        }
    }

    /// Whether an agent is still going.
    ///
    /// **Alive is everything that is not over.** `Finished`, `Failed` and
    /// `Killed` are the three states from which no further transition is
    /// expected and whose process is gone; everything else is alive, including
    /// the three that are obviously so (`Working`, `Starting`, `AwaitingInput`)
    /// and the three that are less so. `Idle` is between turns with the process
    /// still there. `Stalled` is a turn running far past a deadline, which is
    /// running. And `Unknown` is artm *declining to assert* a state — a shell
    /// whose framing broke — which is not evidence of death, so it asks. The
    /// expensive mistake here is in one direction only: a question about a dead
    /// agent is friction, a silent kill of a working one is lost work.
    fn agent_is_alive(&self, run: RunId) -> bool {
        self.roster.get(run).is_none_or(|e| {
            !matches!(e.state, TaskState::Finished | TaskState::Failed | TaskState::Killed)
        })
    }

    /// Whether a pane's child is still going.
    ///
    /// `PaneSummary::exited` is the whole of it: a pane with an exit code in it
    /// has nothing left to kill. A pane this client does not hold is treated as
    /// alive, for the same reason an `Unknown` agent is.
    fn pane_is_alive(&self, pane: artm_core::PaneId) -> bool {
        self.panes.iter().find(|p| p.id == pane).is_none_or(|p| p.exited.is_none())
    }

    /// The question to ask before killing a project, or `None` if there is
    /// nothing alive in it.
    ///
    /// **A project this client is not attached to always asks.** Its agents are
    /// in the roster, but its *panes* are not — `PaneSummary` arrives only for
    /// the attached session — so there is no way to know whether its shells
    /// have exited, and a session always has at least one pane. Assuming they
    /// are alive is the conservative direction, and the question says how many
    /// agents there are so the user is not asked to trust a bare "are you
    /// sure".
    /// What to call a project in a sentence: its label, or its id if this
    /// client has no space for it. Two questions need it, so it is one
    /// accessor — a project the user is asked about by label in one sentence
    /// and by id in another reads as two different projects.
    fn project_name(&self, session: SessionId) -> String {
        self.spaces
            .entries()
            .find(|s| s.session == session)
            .map_or_else(|| session.to_string(), |s| s.label().to_owned())
    }

    fn describe_project(&self, session: SessionId) -> Option<String> {
        let name = self.project_name(session);
        let agents: Vec<RunId> = self
            .roster
            .entries()
            .filter(|e| e.session == Some(session))
            .filter(|e| self.agent_is_alive(e.run))
            .map(|e| e.run)
            .collect();
        let here = self.session == Some(session);
        let shells = if here {
            self.panes.iter().filter(|p| p.run.is_none() && p.exited.is_none()).count()
        } else {
            // Not visible. One is the floor — a session has at least one pane
            // — and the sentence says "at least" rather than claiming a count
            // this client cannot have.
            1
        };
        if agents.is_empty() && shells == 0 {
            return None;
        }
        Some(format!(
            "kill project {name} — {}, {}?",
            plural(agents.len(), "agent"),
            if here { plural(shells, "shell") } else { "its shells".to_owned() }
        ))
    }

    /// The question to ask before closing a tab, or `None` if everything in it
    /// has exited.
    fn describe_tab(&self, window: WindowId) -> Option<String> {
        let position = self.window_order().iter().position(|w| *w == window).map_or(0, |i| i + 1);
        let in_tab = || self.panes.iter().filter(|p| p.window == window);
        let agents = in_tab().filter_map(|p| p.run).filter(|run| self.agent_is_alive(*run)).count();
        let shells = in_tab().filter(|p| p.run.is_none() && p.exited.is_none()).count();
        if agents == 0 && shells == 0 {
            return None;
        }
        Some(format!(
            "close tab {position} — {}, {}?",
            plural(agents, "agent"),
            plural(shells, "shell")
        ))
    }

    /// The question to ask before killing a run, or `None` if it is over.
    fn describe_agent(&self, run: RunId) -> Option<String> {
        if !self.agent_is_alive(run) {
            return None;
        }
        let e = self.roster.get(run);
        let name = e.map_or_else(|| run.to_string(), |e| e.name().to_owned());
        let state = e.map_or(TaskState::Unknown, |e| e.state);
        // `StateGlyph::say` and not `{state:?}` or the wire's spelling: this
        // is the dialog where the user is being asked to destroy something,
        // and it should name the state in the words the sidebar uses.
        let confidence = e.map_or(artm_core::Confidence::Low, |e| e.confidence);
        Some(format!("kill agent {name} — {}?", StateGlyph::say(state, confidence)))
    }

    /// The question to ask before closing a pane, or `None` if its child has
    /// exited.
    fn describe_pane(&self, pane: artm_core::PaneId) -> Option<String> {
        if !self.pane_is_alive(pane) {
            return None;
        }
        let title =
            self.panes.iter().find(|p| p.id == pane).map_or_else(String::new, |p| p.title.clone());
        Some(if title.is_empty() {
            format!("close shell {pane}?")
        } else {
            format!("close shell {title} ({pane})?")
        })
    }

    /// Send a run control for the selected run.
    ///
    /// Which run is a question this answers the same way for every action: the
    /// selected one, else the first in the roster. A key pressed with the
    /// cursor somewhere else should still reach the agent the user means, and
    /// "the one agent there is" is what they mean when there is one.
    ///
    /// One action can be refused before it is sent. `RunAction::Restart` rides
    /// `Features::RUN_RESTART`, and against a daemon built before that bit
    /// existed [`crate::client::Client::request`] would refuse it anyway —
    /// correctly, because the peer would mis-decode the tag rather than ignore
    /// it. The check is repeated here only to choose the *shape* of the
    /// refusal: an `Err` out of this function ends the attachment, and a daemon
    /// being older than its client is a sentence in the status bar, not a
    /// reason to drop the user back to a shell.
    fn control(&mut self, action: RunAction) -> Result<()> {
        let target = self.selected_run().or_else(|| self.roster.sorted().first().map(|e| e.run));
        match target {
            Some(run) => {
                let msg = ClientMsg::RunControl { run, action };
                if let Some(required) = msg.required_feature()
                    && !self.client.negotiated().is_some_and(|n| n.allows(required))
                {
                    self.note(format!(
                        "this daemon did not negotiate {required:?}, so it cannot be asked for \
                         that: it predates the verb. Interrupt and kill still work."
                    ));
                    return Ok(());
                }
                self.last_run = Some(run);
                self.client.request(&msg)
            }
            None => {
                self.note("there is no agent to control".to_owned());
                Ok(())
            }
        }
    }

    /// Tell the daemon how wide the view is now, if it changed.
    fn resize_view(&mut self) -> Result<()> {
        let Ok(shell) = self.bench.view_size(self.screen) else { return Ok(()) };
        if self.sent == Some(shell) {
            return Ok(());
        }
        self.sent = Some(shell);
        // The daemon's answer is authoritative: it replies with a rebuilt
        // layout and snapshots at the geometry it chose, and those are what get
        // drawn. Nothing here assumes its own arithmetic won.
        self.client.resize(shell)
    }

    /// Put the real terminal's input reporting where the pane's child wants it.
    ///
    /// The modes are already here: `Snapshot.modes` and `GridOp::Modes` carry
    /// them and [`crate::mirror`] applies them, so the client's own copy of the
    /// pane's grid knows whether the program in it has asked for mouse
    /// tracking. Nothing read them until now, and two things were wrong as a
    /// result.
    ///
    /// **The mouse.** The client enabled drag tracking at attach and discarded
    /// every drag. A terminal whose drags go to an application stops making its
    /// own selection, so the user lost select-and-copy and no program gained a
    /// mouse — the reports were decoded and dropped. Now tracking follows the
    /// child: `vim` asks and gets it, a shell prompt asks for nothing and the
    /// mouse stays the terminal's, which is where copy-on-select lives.
    ///
    /// `ui.mouse` is the policy over that, and it is read here for the first
    /// time too. `Off` never enables tracking, whatever the child wants.
    /// `Passthrough`, the default, is the child's own modes. `Artm` is artm
    /// taking click and drag for itself, which is what a selection in the
    /// client will need.
    ///
    /// **Application cursor keys.** `InputRouter::set_app_cursor_keys` has
    /// existed, unread, for as long as the router has. A child in DECCKM
    /// expects `ESC O A` for Up and gets `ESC [ A` from artm's re-encoder,
    /// which is a wrong arrow key in every full-screen program — on the slow
    /// path only, which is why it was easy to miss.
    fn follow_modes<B: RenderBackend>(&mut self, backend: &mut B) -> Result<()> {
        use artm_config::schema::MouseMode;
        use artm_grid::ModeFlags;

        let child = self
            .bench
            .view_pane()
            .and_then(|p| self.mirror.get(p))
            .map_or_else(ModeFlags::empty, |m| m.grid().modes());

        const MOUSE: ModeFlags = ModeFlags::MOUSE_CLICK
            .union(ModeFlags::MOUSE_DRAG)
            .union(ModeFlags::MOUSE_MOTION)
            .union(ModeFlags::MOUSE_SGR);
        // Click to focus a pane and drag to select in it, reported in SGR
        // because the old protocol cannot address a column past 223.
        const ARTM: ModeFlags =
            ModeFlags::MOUSE_CLICK.union(ModeFlags::MOUSE_DRAG).union(ModeFlags::MOUSE_SGR);
        let want = match self.mouse {
            MouseMode::Off => ModeFlags::empty(),
            MouseMode::Passthrough => child & MOUSE,
            MouseMode::Artm => ARTM,
            // The default. artm takes the mouse only while the child wants
            // nothing, so a shell prompt gets artm's selection and `vim` gets
            // its own mouse, with no setting to choose between them.
            MouseMode::Auto => {
                if (child & MOUSE).is_empty() {
                    ARTM
                } else {
                    child & MOUSE
                }
            }
        };
        self.router.set_app_cursor_keys(child.contains(ModeFlags::APP_CURSOR_KEYS));
        // Decoding follows the same decision tracking does, per frame. An
        // event artm declines to act on is an event nobody forwards, so a
        // decoder left on while the child holds the mouse swallows every
        // report — which is a pane whose mouse silently stops working.
        self.router.set_decode_mouse(self.artm_holds_the_mouse());
        // The backend diffs against what it last emitted, so this is a call per
        // frame and a write only on a change.
        backend.set_input_modes(want)
    }

    /// Re-measure the terminal and follow it.
    fn check_size<R: Driver, B: RenderBackend>(
        &mut self,
        driver: &mut R,
        backend: &mut B,
    ) -> Result<()> {
        let Some(size) = driver.screen_size() else { return Ok(()) };
        if size == self.screen {
            return Ok(());
        }
        self.screen = size;
        // The panes moved, so the cells a *mouse* selection named are not the
        // cells it was made of any more. Dropping it is the same decision as
        // dropping it when the content scrolls, for the same reason — and a
        // keyboard selection survives a resize for the same reason it survives
        // the pane printing: its ends are lines, and a line is still that line
        // at another width. The rows it covers are re-served at the new height
        // by the refresh `resize_local` asks for.
        if matches!(self.marked, Some(Marked::Mouse(_))) {
            self.marked = None;
        }
        self.painter.resize(size);
        self.painter.invalidate();
        backend.resize(size);
        self.needs_paint = true;
        self.resize_view()
    }

    /// Compose and present one frame, if anything changed.
    ///
    /// A terminal too small for the layout gets one clipped line saying so,
    /// rather than the previous frame left standing. Setting the note and
    /// returning could not work and did not: the note is drawn by the status
    /// row, the status row is part of the frame this arm is declining to draw,
    /// so the sentence explaining the freeze went to a screen nobody would see.
    /// What the user got was a stale, misaligned frame indistinguishable from a
    /// hang. See [`crate::paint::Painter::paint_too_small`].
    ///
    /// The note is still set, for the frame after the terminal grows back.
    fn paint<B: RenderBackend>(&mut self, backend: &mut B) -> Result<()> {
        if !self.needs_paint {
            return Ok(());
        }
        if self.bench.rects(self.screen).is_err() {
            self.note(format!(
                "the layout needs at least {}x{}; this terminal is {}x{}",
                crate::workbench::MIN_COLS,
                crate::workbench::MIN_ROWS,
                self.screen.cols,
                self.screen.rows
            ));
            // After the note, because `note` asks for a repaint and this arm
            // has just served one.
            self.needs_paint = false;
            // The short form, which is the one that has to survive the screen
            // it is reporting on: the sentence above is 48 columns and this arm
            // is reached at 40.
            self.painter.paint_too_small(
                backend,
                &format!(
                    "artm needs {}x{} (now {}x{})",
                    crate::workbench::MIN_COLS,
                    crate::workbench::MIN_ROWS,
                    self.screen.cols,
                    self.screen.rows
                ),
            )?;
            return Ok(());
        }
        self.needs_paint = false;
        self.note_seen();
        let panel = self.panel();
        self.painter.set_panel(panel);
        self.painter.set_toast(self.note.as_ref().map(|(text, _)| text.clone()));
        self.painter.set_view_title(self.view_title());
        self.painter.set_sidebar_title(self.sidebar_title());
        let status = self.status_row();
        let cursor = self.cursor();
        let content = crate::paint::compose_panes(
            &self.bench,
            &self.mirror,
            &self.tree,
            &self.tree_view(),
            self.screen,
        );
        let highlight = self.highlight();
        self.painter.paint_line(backend, &self.bench, &content, &status, cursor, &highlight)?;
        Ok(())
    }

    /// Clear the unseen mark on whatever this frame is about to show.
    ///
    /// Called from the frame rather than from a keystroke, because *focus* is
    /// what clears it and focus here is the sidebar's cursor: the cursor
    /// decides what the view shows, so a run the cursor is on is a run being
    /// looked at, and a second answer to "which agent are you looking at" is
    /// the one thing requirement 2 of
    /// [The panes](../../SPEC.md#the-panes) forbids.
    ///
    /// Before the compose, not after: by the time a row reaches the screen the
    /// user has seen it, so a frame that drew `◆` and *then* recorded the look
    /// would have to be followed by a second frame drawing `✓`, and the row
    /// would flicker with no state behind the change.
    ///
    /// **One run, and only while the terminal has the focus.** The whole
    /// window's panes used to clear together, which was right while a window
    /// could show several; the client draws one view now, so a neighbour in the
    /// same window has not been looked at. And a view on a screen nobody is
    /// in front of has not been looked at either: looking is what takes a
    /// finish out of the inbox, so it must not happen in the dark.
    fn note_seen(&mut self) {
        if !self.focused {
            return;
        }
        let Some(run) = self.tree.selected_agent() else { return };
        self.roster.mark_seen(run);
    }

    /// Open `what`, unless it was what was already open.
    ///
    /// `was` is the overlay this action closed on its way in, so pressing a
    /// view's own binding twice closes it and pressing another view's opens
    /// that one instead. Compared by reference because two of the five
    /// variants carry a model and so [`Overlay`] is not `Copy`; a prompt is
    /// never equal to a view, so a key that opens a view with a prompt up
    /// opens it — which cannot happen anyway, since a prompt has the keyboard.
    fn toggle_overlay(&mut self, was: Option<Overlay>, what: Overlay) {
        self.overlay = (was.as_ref() != Some(&what)).then_some(what);
        self.clear_note();
    }

    /// The overlay as this frame should draw it.
    ///
    /// Rebuilt per frame from whatever the open overlay is a view *of* — the
    /// router's own keymap and mode, the event ring, the roster, or the buffer
    /// somebody is typing into — so a panel and the thing it describes cannot
    /// disagree: there is no second copy of the bindings or of the events
    /// anywhere in this loop, and no laid-out box that outlived the state it
    /// was drawn from. `None` when nothing is open, or when the terminal is too
    /// small to hold a box, which each panel decides rather than this loop.
    ///
    /// A **half-typed chord** shows what may follow it rather than the whole
    /// mode's menu, which is what `keymap.which_key_delay` raises the panel
    /// *for*: the question a user who has pressed the leader and stopped is
    /// asking is "what is under this key", and the answer to that is the menu
    /// under the prefix. The prefix is the router's, so the panel and the keys
    /// that would resolve are looked up the same way.
    fn panel(&self) -> Option<crate::help::Panel> {
        let (area, _) = Workbench::split_status(self.screen).ok()?;
        let panel = self.laid_out_panel(area)?;
        Some(self.place_against_the_view(panel, area))
    }

    /// Move a panel so its edges line up with something on the screen.
    ///
    /// Each panel centres itself in the area below the status row, sidebar
    /// included, so a wide one — the key menu — began a few columns into the
    /// sidebar and left a sliver of it showing, cut mid-word. A panel narrow
    /// enough for the view is centred in the view, which is what it is about;
    /// a wider one starts at the screen's left edge and covers the sidebar
    /// whole. Only the box moves: the cursor, highlight and accents are in the
    /// panel's own coordinates and go with it.
    fn place_against_the_view(
        &self,
        mut panel: crate::help::Panel,
        area: artm_core::Rect,
    ) -> crate::help::Panel {
        let view = self
            .bench
            .rects(self.screen)
            .ok()
            .and_then(|rs| rs.into_iter().find(|(r, _)| *r == PaneRole::View).map(|(_, r)| r));
        let Some(view) = view else { return panel };
        let w = panel.rect.w;
        panel.rect.x = if w <= view.w { view.x + (view.w - w) / 2 } else { area.x };
        panel
    }

    /// The open overlay's panel, centred in `area` as each one lays itself
    /// out; [`Self::panel`] then lines it up with the view.
    fn laid_out_panel(&self, area: artm_core::Rect) -> Option<crate::help::Panel> {
        match self.overlay.as_ref()? {
            Overlay::WhichKey => {
                let keys = self.router.pending_keys();
                if keys.is_empty() && !self.router.in_oneshot() {
                    return crate::help::Panel::for_mode(
                        self.router.keymap(),
                        self.router.mode(),
                        area,
                        self.bench.focus().focus(),
                    );
                }
                // A one-shot chord resolves against normal mode's bindings
                // whatever mode it was started from, so the menu has to be
                // looked up there too or `<C-Space>` at a shell prompt would
                // draw an empty box. Right after the prefix `keys` is empty,
                // and the menu is the whole of normal mode.
                let mode = if self.router.in_oneshot() { Mode::Normal } else { self.router.mode() };
                let mut rows = crate::help::menu(
                    self.router.keymap(),
                    mode,
                    &keys,
                    self.bench.focus().focus(),
                );
                // A prefix that is *also* a binding has something to say that
                // no continuation lists: what happens if you stop here. `[` was
                // the case — `mode.copy`, and the front of `[ a` and `[ w` —
                // and a user's keymap can still make one; without this row the panel shows two continuations for a
                // key whose own meaning is the one most people pressed it for.
                // It leads, because it is what the key alone does.
                if let Some(binding) =
                    self.router.keymap().get(mode, &artm_config::Chord(keys.clone()))
                {
                    rows.insert(
                        0,
                        crate::help::Entry {
                            // It leads whatever its group: what the key does
                            // alone is the first answer to "what is this key".
                            group: artm_config::Group::Move,
                            ..crate::help::Entry::of("(alone)".to_owned(), binding)
                        },
                    );
                }
                let title = format!("keys · {} …", self.router.pending_chord());
                crate::help::Panel::place(&title, &rows, area)
            }
            Overlay::EventLog => self.events.panel(area),
            Overlay::Dashboard(picker) => {
                let table = self.table();
                let (header, rows) = table.rows(self.dashboard_cols());
                let mut live = picker.clone();
                live.refresh(table.caption(), rows, Some(header));
                live.panel(area)
            }
            Overlay::Prompt { prompt, .. } => prompt.panel(area),
            Overlay::Confirm { confirm, .. } => confirm.panel(area),
            Overlay::Picker(picker) => picker.panel(area),
            Overlay::Form { form, .. } => form.panel(area),
        }
    }

    /// Which overlay is open, for a test and for a caller that wants to know.
    ///
    /// Borrowed rather than copied, because two of the variants carry a model.
    #[must_use]
    pub const fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    /// Whether the which-key panel is open, for a test and for a status row.
    #[must_use]
    pub const fn help_is_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::WhichKey))
    }

    /// The events this client has kept, for a test.
    #[must_use]
    pub const fn event_log(&self) -> &crate::views::EventLog {
        &self.events
    }

    /// Whether a prompt or a picker has the keyboard, for a test.
    #[must_use]
    pub const fn overlay_has_keyboard(&self) -> bool {
        match &self.overlay {
            Some(o) => o.captures(),
            None => false,
        }
    }

    /// What a prompt currently holds, for a test.
    ///
    /// `None` when no prompt is open, which is a different thing from an open
    /// prompt with an empty buffer — and a test that could not tell those apart
    /// would pass on a client that never opened one.
    #[must_use]
    pub fn prompt_text(&self) -> Option<String> {
        match &self.overlay {
            Some(Overlay::Prompt { prompt, .. }) => Some(prompt.text()),
            _ => None,
        }
    }

    /// What a picker is offering, for a test.
    #[must_use]
    pub fn picker_rows(&self) -> Option<Vec<String>> {
        match &self.overlay {
            Some(Overlay::Picker(p)) => Some(p.rows().iter().map(|r| r.label.clone()).collect()),
            _ => None,
        }
    }

    /// Where the terminal's cursor goes.
    ///
    /// Only for the focused pane, and only when the shell's grid is actually
    /// authoritative: parking a cursor inside a pane that is waiting for a
    /// snapshot would point at a cell nobody has sent yet.
    ///
    /// **Copy mode's cursor wins over the shell's**, and that is the answer to
    /// a question this used to resolve by showing nothing: while a window of
    /// history is drawn, the shell's cursor is at a live position that is not
    /// on this screen, so a block in the middle of a page of history would
    /// point at a cell that is not where it is. Copy mode's own cursor *is* on
    /// this screen — that is what it is for — so it is drawn there, resolved
    /// through the same window everything else in copy mode is resolved
    /// through. Without a copy cursor and with a window up there is still
    /// nothing honest to draw.
    fn cursor(&self) -> Option<(PaneRole, Pos, artm_grid::CursorShape, bool)> {
        let role = self.bench.focus();
        if !role.is_mirrored() {
            return None;
        }
        let m = self.bench.bound_pane(role).and_then(|p| self.mirror.get(p))?;
        if !m.is_primed() || m.is_stale() {
            return None;
        }
        if let Some(cur) = self.copy_cursor
            && role == PaneRole::View
            && let Some(w) = self.copy_window()
        {
            let at = w.clamp(cur);
            if let Some(row) = w.row_of(at.line) {
                return Some((role, Pos::new(at.col, row), artm_grid::CursorShape::Block, true));
            }
        }
        if m.is_scrolled() {
            return None;
        }
        let c = m.grid().cursor();
        Some((role, c.pos, c.shape, c.visible))
    }

    /// The mouse's selection, if the mouse is what made the one there is.
    ///
    /// For a test, and it reads as the invariant it is: asking for the mouse's
    /// selection and getting `None` while a keyboard selection is up is the
    /// whole of "never both".
    #[cfg(test)]
    const fn mouse_selection(&self) -> Option<Selection> {
        match self.marked {
            Some(Marked::Mouse(s)) => Some(s),
            Some(Marked::Keys(_)) | None => None,
        }
    }

    /// Copy mode's cursor, for a test and for a caller that wants to know.
    #[must_use]
    pub const fn copy_cursor(&self) -> Option<copy::Cursor> {
        self.copy_cursor
    }

    /// The pattern `n` would repeat, for a test.
    ///
    /// `None` and `Some("")` are different answers and a test has to be able to
    /// tell them apart: a prompt that was abandoned must leave the first, and a
    /// prompt accepted empty must not become the second.
    #[must_use]
    pub fn last_pattern(&self) -> Option<&str> {
        self.pattern.as_ref().map(|(p, _)| p.as_str())
    }

    /// What is selected right now, as text, whichever hand made it.
    ///
    /// For a test: the yank path goes through the backend, and asserting on a
    /// selection by asserting on a clipboard write would be asserting on two
    /// things.
    #[must_use]
    pub fn marked_text(&self) -> Option<String> {
        match self.marked {
            Some(Marked::Keys(v)) => self.copy_window().map(|w| v.text(w)),
            Some(Marked::Mouse(s)) => {
                let m = self.bench.view_pane().and_then(|p| self.mirror.get(p))?;
                Some(s.text(m.grid()))
            }
            None => None,
        }
    }

    /// How far back the shown pane's view is, or `None` if it is live.
    ///
    /// Read from the window the daemon served rather than from what was asked
    /// for, so a scroll that hit the oldest retained line reports where it
    /// actually stopped.
    #[must_use]
    pub fn scrolled_back(&self) -> Option<i64> {
        let m = self.bench.view_pane().and_then(|p| self.mirror.get(p))?;
        m.scroll_view().map(crate::mirror::ScrollView::offset)
    }

    /// The status row: the mode, the counts, and what just happened.
    ///
    /// The roster's own summary rather than a recount, so the number on the
    /// status row and the number at the top of the roster pane cannot disagree
    /// about what counts as waiting.
    ///
    /// Composed to this client's width through `Self::status_segments`, so a
    /// narrow terminal loses the segments nothing depends on rather than the
    /// end of the row.
    #[must_use]
    pub fn status_line(&self) -> String {
        self.status_row().text().trim_end().to_owned()
    }

    /// The status row as it is drawn, in its colours.
    #[must_use]
    pub fn status_row(&self) -> StyledLine {
        Segment::compose_line(&self.status_segments(), usize::from(self.screen.cols))
    }

    /// The status row as prioritised segments, before any of it is dropped.
    ///
    /// **This used to be one flat `String` built with `push_str`, and the
    /// compositor clipped it at the right edge.** Segments were appended in the
    /// order `mode · roster · session · tabs · turn · focus:lease · scrolled ·
    /// lagged · pending · note`, so the *last* things appended were the first
    /// things lost -- and those were `"events were dropped"`, the half-typed
    /// chord, and [`Self::note`], which is the client's only channel for what
    /// just happened. On an 80-column terminal with a session name, a tab list
    /// and a lease description, the note was frequently off the end, and every
    /// refusal in the attach loop goes through the note.
    ///
    /// The comment that defended that ordering argued the volatile segments
    /// were "the ones worth losing to a clip". It has it backwards: the tab
    /// list is re-derivable by looking at the screen, and the note is the only
    /// copy of a sentence the user needs *now*. So priority is the inverse of
    /// durability -- the more a segment is a standing fact about the session,
    /// the more cheaply it can go, because the screen says it anyway.
    fn status_segments(&self) -> Vec<Segment> {
        let brand = artm_term::Brand::new(self.appearance, self.caps.truecolor);
        // The mode, as a chip in artm's own colour whenever keys do something
        // other than reach the pane. Insert is the mode nobody needs warning
        // about, so it is the one drawn in the terminal's own colours; every
        // other mode is the one where `j` does not type a `j`.
        let mode = self.router.mode();
        let mut out =
            vec![Segment::new(Priority::Mode, mode.indicator()).look(if mode.passes_to_pane() {
                Look::Strong
            } else {
                Look::Chip(brand.accent)
            })];
        out.extend(self.attention_segments());
        // **The pointer to the keyboard, which the product had nowhere.**
        // `help.rs` reads the live keymap and builds the best which-key panel in
        // this category, and nothing told the user it existed. Zellij's
        // most-cited advantage over tmux is exactly this.
        //
        // Dropped once the panel has been opened in this attachment, so it is
        // onboarding rather than furniture -- and the chord is resolved from the
        // keymap, not written here, for the reason the panel itself is.
        if !self.help_seen
            && let Some(mut chord) = self.router.keymap().chord_for(Mode::Normal, "view.which_key")
        {
            // `chord_for` spells it from insert mode, `<C-Space> ?`. In
            // normal mode the prefix is not part of it: `?` alone opens the
            // panel, and the row should not teach a longer chord than the one
            // that works where the user is.
            let keymap = self.router.keymap();
            if self.router.mode() == Mode::Normal
                && chord.0.len() > 1
                && keymap.prefix.is_some_and(|p| chord.0.first() == Some(&p))
            {
                chord.0.remove(0);
            }
            out.push(
                Segment::new(Priority::Hint, format!("{chord} keys")).look(Look::Quiet).on_right(),
            );
        }
        if !self.session_name.is_empty() {
            out.push(Segment::new(Priority::Session, &self.session_name).on_right());
        }
        // Only when there is more than one: `tabs [1]` beside a project that
        // has one window is a segment of row spent saying nothing, and the
        // sidebar draws no tab rows for one window either.
        if self.session.is_some() && self.window_order().len() > 1 {
            out.push(
                Segment::new(Priority::Tabs, tabs(&self.window_order(), self.active_window))
                    .on_right(),
            );
        }
        // **Only when typing would be refused.** The segment used to say the
        // lease in every state -- `view: waiting on you` beside a view titled
        // `waiting 11m`, `view: yours` while typing worked, and `agents: lease
        // unknown -- artm will not type blind` whenever the sidebar had focus,
        // where nobody types. Four of the five said nothing the screen did not;
        // the one worth a segment is "your keys will not reach this", and only
        // in a mode where keys would otherwise go to the pane.
        if mode.passes_to_pane()
            && self.bench.focus() == PaneRole::View
            // Derived afresh as well as read: the stored lease follows the
            // tree's rebuilds, and a shell that exits between two of them is
            // already refusing keys.
            && let Some(why) = self
                .bench
                .lease_of(PaneRole::View)
                .refusal()
                .or_else(|| self.derive_view_lease().refusal())
        {
            out.push(Segment::new(Priority::Lease, why).look(Look::Strong));
        }
        if let Some(back) = self.scrolled_back() {
            // A screen showing the past must say so. Without this the only
            // difference between a scrolled pane and a hung one is that the
            // hung one eventually prints something -- which is why this
            // outranks the session name and the tabs.
            out.push(Segment::new(Priority::Scrolled, format!("{back} lines back")));
        }
        if self.roster.is_lagged() {
            out.push(Segment::new(Priority::Lagged, "events were dropped"));
        }
        // Lagged's rank, for Lagged's reason: while it is true, nothing else
        // on the screen can be taken at face value.
        if self.other_build {
            out.push(
                Segment::new(Priority::Lagged, crate::build::STATUS_SEGMENT).look(Look::Strong),
            );
        }
        if !self.pending.is_empty() {
            out.push(Segment::new(Priority::Pending, &self.pending));
        }
        // The note is not here: it is a toast over the view now. See
        // `Painter::set_toast`.
        out
    }

    /// The agents that want you, and the ones that are busy, as the row's
    /// left zone after the mode.
    ///
    /// **Waiting is a chip in the attention colour**, `◐ 1 waiting`, and it
    /// is there only while something is: the colour the product reserves for
    /// "artm needs you" is spent on the status row exactly when artm does.
    /// The other counts are the same glyphs as the sidebar's tallies, in the
    /// same colours, and only above zero, because `0 working` is a number
    /// nobody acts on.
    ///
    /// A *maybe* keeps its qualifier: `(+1?)` beside the chip, never folded
    /// into it, for the rule that an uncertain state never renders like a
    /// certain one.
    fn attention_segments(&self) -> Vec<Segment> {
        use crate::status::RowStatus;
        let (mut certain, mut maybe) = (0usize, 0usize);
        let mut counts: Vec<(RowStatus, usize)> = Vec::new();
        for e in self.roster.entries() {
            let status = self.roster.row_status(e);
            if status == RowStatus::Awaiting {
                if e.confidence == artm_core::Confidence::Certain {
                    certain += 1;
                } else {
                    maybe += 1;
                }
                continue;
            }
            match counts.iter_mut().find(|(s, _)| *s == status) {
                Some((_, n)) => *n += 1,
                None => counts.push((status, 1)),
            }
        }
        let colour = |s: RowStatus| {
            s.colour(self.appearance).map_or(artm_grid::Color::DEFAULT, artm_grid::Color::indexed)
        };
        let mut out = Vec::new();
        // **The inbox first**: everything that needs you, across every
        // project, which is the queue `n` walks. The counts after it say what
        // kind of thing is in it; this says how much there is.
        let inbox = self.roster.inbox().len();
        if inbox > 0 {
            out.push(Segment::new(Priority::Roster, format!("inbox {inbox}")).look(Look::Strong));
        }
        if certain > 0 {
            let glyph = RowStatus::Awaiting.glyph();
            out.push(
                Segment::new(Priority::Roster, format!("{glyph} {certain} waiting"))
                    .look(Look::Chip(colour(RowStatus::Awaiting))),
            );
        }
        if maybe > 0 {
            let words = if certain > 0 {
                format!("(+{maybe}?)")
            } else {
                format!("{}? {maybe} waiting?", RowStatus::Awaiting.glyph())
            };
            out.push(
                Segment::new(Priority::Roster, words)
                    .look(Look::Tinted(colour(RowStatus::Awaiting))),
            );
        }
        // In the sidebar's own order, and only the states somebody acts on: a
        // seen finish, an idle prompt and a kill are history, not news.
        for status in RowStatus::ALL {
            if matches!(
                status,
                RowStatus::Awaiting
                    | RowStatus::Finished
                    | RowStatus::Idle
                    | RowStatus::Starting
                    | RowStatus::Killed
            ) {
                continue;
            }
            if let Some((_, n)) = counts.iter().find(|(s, _)| *s == status) {
                out.push(
                    Segment::new(Priority::Roster, format!("{} {n}", status.glyph()))
                        .look(Look::Tinted(colour(status))),
                );
            }
        }
        out
    }

    /// The sidebar frame's words after the wordmark: how many projects this
    /// daemon holds, so a project scrolled off the bottom is still counted.
    #[must_use]
    pub fn sidebar_title(&self) -> Option<String> {
        match self.spaces.entries().count() {
            0 => None,
            1 => Some("1 project".to_owned()),
            n => Some(format!("{n} projects")),
        }
    }

    /// The view's frame title: what it shows, and in what state.
    ///
    /// `◐ fix-cart-total · waiting 41s` for an agent, `▫ shell` for a pane
    /// with none, and `None` — the plain `view` — when the view shows nothing
    /// of this session. In English words, not the wire's: `awaiting_input` is
    /// what `--json` says.
    ///
    /// **An agent in another project is titled too**, with its project after
    /// its name: `✗ typecheck · infra · failed 2m`. The view cannot show its
    /// screen, but the cursor is on it and the roster knows its state, and a
    /// frame titled `view` over a sentence was an empty screen at exactly the
    /// moment you are deciding whether to go there.
    #[must_use]
    pub fn view_title(&self) -> Option<String> {
        let Some(pane) = self.bench.view_pane() else {
            let e = self.tree.selected_agent().and_then(|r| self.roster.get(r))?;
            let session = e.session.filter(|s| Some(*s) != self.session)?;
            let project = self
                .spaces
                .entries()
                .find(|s| s.session == session)
                .map(crate::spaces::Space::label);
            return Some(self.run_title(e, project));
        };
        if let Some(e) = self.roster.entries().find(|e| e.pane == pane) {
            return Some(self.run_title(e, None));
        }
        let p = self.panes.iter().find(|p| p.id == pane)?;
        Some(format!("{} {}", crate::spaces::SHELL, p.title))
    }

    /// One run as a frame title: glyph, name, the project when it is not this
    /// one, the state in words with its age, and an exit code if it has one.
    fn run_title(&self, e: &crate::status::RosterEntry, project: Option<&str>) -> String {
        use std::fmt::Write as _;
        let status = self.roster.row_status(e);
        let glyph = StateGlyph::for_row_in(status, e.confidence, self.caps.unicode).render();
        let mut s = format!("{} {}", glyph.trim_end(), e.name());
        if let Some(project) = project {
            let _ = write!(s, " · {project}");
        }
        let _ = write!(s, " · {}", status.phrase());
        if let Some(since) = e.since_ms {
            let now = crate::cli::epoch_ms();
            let _ = write!(s, " {}", crate::tree::age(now.saturating_sub(since)));
        }
        if let Some(code) = e.exit_code {
            let _ = write!(s, " · exit {code}");
        }
        s
    }
}

/// How wide the agents picker draws a glyph and a name, before the project.
///
/// The roster draws its own lines to a width and a picker is wider than the
/// sidebar, so this is the width the name is *made* at, and the project goes
/// after it; [`crate::picker::Picker::panel`] is what clips the whole row to
/// the box the screen turned out to allow.
const AGENT_NAME_COLS: u16 = 40;

/// The commands `:` takes, as a wrong command is answered with them.
const COMMANDS: &str = "`:detach`, `:new [name]`, `:label <text>`, `:kill-session` and `:keys`";

/// The line under the command prompt.
///
/// Short enough not to widen the box past a narrow terminal. The full spelling
/// is what a wrong command is refused with, where there is a status row to put
/// it on.
const COMMAND_HINT: &str = ":detach :new :label :kill-session :keys · <Esc> abandons";

/// Why `agent.broadcast` names itself instead of sending anything.
///
/// The binding promises one line of text to every agent and the protocol has no
/// message for it: all a client can send is one [`ClientMsg::Input`] per pane.
/// Two things make that the wrong shape rather than merely a loop to write.
///
/// **It cannot mean "every agent".** The daemon resolves a `PaneId` through the
/// client's attachment and refuses anything else, so a client-side fan-out
/// reaches the agents in *this* session and silently misses the ones the
/// sidebar is drawing under every other project. A broadcast that quietly
/// covers a quarter of the roster is worse than a key that says it cannot do
/// it, because nothing on the screen says which agents were missed.
///
/// **It cannot be aimed.** An `Input` is bytes into whatever the pane's child is
/// doing right now, and the only fact this client has about that is a
/// `TaskState` with a `Confidence` — [`crate::status`]'s whole argument is that
/// a maybe must not be acted on as a certainty. Typing into one agent on that
/// basis is the user's decision, made a pane at a time with the pane in front of
/// them; doing it to twenty at once is artm making it for them.
///
/// What is missing is a daemon-side broadcast that reports which agents it
/// reached, or per-run evidence that an agent is at a prompt. Either is a
/// protocol change, which is not this crate's to make.
const BROADCAST_REFUSAL: &str = "agent.broadcast is refused: the protocol has no broadcast, and a client-side one would \
     reach only this session's agents and type into whatever the rest are running";

/// What `g` says with no `[[harness]]` to start.
const NO_HARNESS: &str = "no harness is configured; see `[[harness]]` in artm-config's SPEC";

/// Option values as a spawn picker row shows them: `opus · high`.
fn values_of(options: &[(String, String)]) -> String {
    options.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(" \u{b7} ")
}

/// What to say about a mode this client has nothing behind.
///
/// `:` used to be the worst of these: it switched to command mode, command mode
/// had no line editor and no `<Esc>` either, and the only visible difference was
/// three letters on the status row — which is indistinguishable from a client
/// that has stopped responding. The keymap now has a way out of every mode
/// ([`artm_config::Keymap::is_escapable`]), and command mode now opens its
/// prompt in the same breath as the mode switch, so it is off this list. What is
/// left says what happened and which key undoes it, for the same reason an
/// unimplemented *action* names itself rather than doing nothing.
fn unserved_mode(mode: Mode) -> Option<String> {
    let what = match mode {
        // Search has both halves now — the prompt reads the line and
        // `copy::Scan` looks through the rows — so what is left to say about
        // the *mode* is that it is not where search lives.
        Mode::Search => "search is a key rather than a mode; / and ? open its prompt in copy mode",
        Mode::Picker => "a picker is a key rather than a mode; try <C-Space> a",
        Mode::Dashboard => "the dashboard is `artm dash`; this mode draws nothing",
        Mode::PaneResize => "resizing is `<C-w>` plus a direction in normal mode",
        Mode::Insert
        | Mode::Normal
        | Mode::Copy
        | Mode::Command
        | Mode::Visual
        | Mode::VisualLine
        | Mode::VisualBlock => return None,
    };
    Some(format!("{what} — <Esc> leaves {} mode", mode.name()))
}

/// Whether this mode is one in which a pane may stay scrolled back.
///
/// Copy mode and the three visual modes read what the pane has already printed;
/// every other mode is about the live screen, and insert mode *types* into it.
/// Leaving the first group for the second is what puts the view back on the
/// bottom, so there is no way to be typing into a screen artm is not showing.
const fn reads_history(mode: Mode) -> bool {
    matches!(mode, Mode::Copy | Mode::Visual | Mode::VisualLine | Mode::VisualBlock)
}

/// The direction a `pane.focus_*` action means.
fn focus_dir(action: &str) -> Option<Dir> {
    match action {
        "pane.focus_left" => Some(Dir::Left),
        "pane.focus_right" => Some(Dir::Right),
        "pane.focus_up" => Some(Dir::Up),
        "pane.focus_down" => Some(Dir::Down),
        _ => None,
    }
}

/// The direction a `pane.resize_*` action means.
fn resize_dir(action: &str) -> Option<Dir> {
    match action {
        "pane.resize_left" => Some(Dir::Left),
        "pane.resize_right" => Some(Dir::Right),
        "pane.resize_up" => Some(Dir::Up),
        "pane.resize_down" => Some(Dir::Down),
        _ => None,
    }
}

const fn dir_name(dir: Dir) -> &'static str {
    match dir {
        Dir::Left => "left",
        Dir::Right => "right",
        Dir::Up => "top",
        Dir::Down => "bottom",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{Loopback, Peer, loopback};
    use artm_core::{
        Confidence, Key as _, PaneId, Rect, TaskState, Urgency, WindowId, WorkspaceId,
    };
    use artm_grid::{Grid, Limits};
    use artm_proto::{AnyCodec, Event, Features, Payload, RunEvent, SessionSummary, event::Reason};
    use artm_term::NullBackend;

    const SCREEN: Size = Size { cols: 120, rows: 40 };

    /// A [`Driver`] that reads from a script instead of from a terminal.
    ///
    /// Both descriptors are always reported ready, which is simpler and more
    /// hostile than a real poll: every pass reads the socket, so a `pump` that
    /// mishandled "nothing there" shows up immediately. An exhausted script
    /// then reads zero bytes, which is what a closed terminal looks like, so a
    /// test that does not end the loop some other way ends it by detaching
    /// rather than by spinning.
    #[derive(Debug, Default)]
    struct Scripted {
        input: std::collections::VecDeque<Vec<u8>>,
        size: Option<Size>,
        /// Fails the test rather than spinning forever if nothing ends the loop.
        waits: usize,
        /// Whether the terminal is reported ready to read.
        ///
        /// True for a script, because that is the hostile default this fixture
        /// was built for. A test about what arrives on the **wire** turns it
        /// off: an exhausted script reads zero bytes, a zero-byte read is a
        /// terminal that has gone away, and the loop detaches — so a
        /// wire-driven test that stepped twice with an empty script would find
        /// its second step had already exited. See [`Scripted::wire_only`].
        input_ready: bool,
    }

    impl Scripted {
        fn new(keys: &[&[u8]]) -> Self {
            Self {
                input: keys.iter().map(|k| k.to_vec()).collect(),
                size: Some(SCREEN),
                waits: 0,
                input_ready: true,
            }
        }

        fn empty() -> Self {
            Self::new(&[])
        }

        /// A driver whose terminal never has anything to say, so the loop can
        /// be stepped as many times as the wire needs.
        fn wire_only() -> Self {
            Self { input_ready: false, ..Self::new(&[]) }
        }
    }

    impl Driver for Scripted {
        fn wait(&mut self, _timeout: Duration) -> Result<Wake> {
            self.waits += 1;
            assert!(self.waits < 64, "the attach loop did not stop when it should have");
            Ok(Wake { input: self.input_ready, wire: true, resized: false })
        }

        fn read_input(&mut self, buf: &mut [u8]) -> Result<usize> {
            let Some(next) = self.input.pop_front() else { return Ok(0) };
            let n = next.len().min(buf.len());
            buf[..n].copy_from_slice(&next[..n]);
            Ok(n)
        }

        fn screen_size(&mut self) -> Option<Size> {
            self.size
        }
    }

    fn config() -> artm_config::Loaded {
        // Rooted at a directory that does not exist, so the loaded keymap is
        // `DEFAULT_BINDINGS` and nothing else: a test that read the developer's
        // own `~/.config/artm` would pass or fail depending on whose machine it
        // ran on.
        let mut loaded = artm_config::Loader::new(artm_config::Paths::rooted(
            std::path::Path::new("/nonexistent/artm-attach-tests"),
        ))
        .load()
        .expect("the defaults must load with no files present");
        // **No test in this crate runs a clipboard tool.** `ui.clipboard` is
        // `auto` by default, which on a developer's own machine finds `wl-copy`
        // or `xclip` on `PATH` and would hand it the text on every copy test --
        // a suite whose behaviour depends on what is installed, spawning real
        // processes from a client that owns a terminal. The sequence is what
        // these tests are about; the helper has its own, in `artm-term`, which
        // spawns nothing either.
        loaded.config.ui.clipboard = artm_config::schema::ClipboardMode::Osc52;
        loaded
    }

    /// The defaults, with warnings bolted on. `Loaded::warnings` is a plain
    /// field, so a test does not have to arrange a broken configuration on disk
    /// to ask what the client does with one.
    fn config_warning(warnings: &[&str]) -> artm_config::Loaded {
        let mut loaded = config();
        loaded.warnings = warnings.iter().map(|w| (*w).to_owned()).collect();
        loaded
    }

    fn pane_id(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn pane(n: u32, run: Option<artm_core::RunId>) -> artm_proto::PaneSummary {
        artm_proto::PaneSummary {
            id: pane_id(n),
            window: WindowId::from_parts(0, 1),
            title: format!("pane {n}"),
            size: Size::new(60, 39),
            rect: Rect::new(0, 0, 60, 39),
            run,
            state: None,
            exited: None,
        }
    }

    fn snapshot(panes: Vec<artm_proto::PaneSummary>) -> SessionSnapshot {
        let focus = panes.first().map_or_else(|| pane_id(0), |p| p.id);
        SessionSnapshot {
            summary: SessionSummary {
                id: SessionId::from_parts(1, 1),
                name: "work".to_owned(),
                workspace: WorkspaceId::from_parts(1, 1),
                worktree: None,
                panes: u32::try_from(panes.len()).unwrap_or(0),
                windows: 1,
                attached: 1,
                run_states: Vec::new(),
                created_ms: 0,
                last_activity_ms: 0,
                memory_bytes: 0,
            },
            panes,
            focus,
            active_window: WindowId::from_parts(0, 1),
        }
    }

    /// A grid carrying one line, as a pane's authoritative state.
    fn grid_with(text: &str, size: Size) -> Grid {
        let mut g = Grid::new(size, Limits::tiny());
        g.feed(text.as_bytes());
        g
    }

    fn snap_of(g: &Grid) -> artm_grid::Snapshot {
        g.snapshot(artm_core::Region::viewport(g.size()))
    }

    /// Handshake, attach, and the snapshots a real daemon sends with it.
    ///
    /// The peer answers out of artm-proto's own `accept`, so this is the real
    /// negotiation and not a restatement of it.
    fn attached(
        panes: Vec<artm_proto::PaneSummary>,
        content: &[(PaneId, &Grid)],
    ) -> (Attachment<Loopback>, Peer) {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("the offer must go out");
        let hello = peer.expect_one().expect("a Hello must arrive");
        peer.answer_hello(&hello, Features::daemon_default(), true, false)
            .expect("the peer must answer");
        client.settle().expect("the handshake must settle");

        let snap = snapshot(panes);
        peer.say(&DaemonMsg::Attached { session: Box::new(snap), epoch: 1 })
            .expect("the peer must say Attached");
        for (id, g) in content {
            peer.say(&DaemonMsg::Snapshot { pane: *id, grid: Box::new(snap_of(g)) })
                .expect("the peer must send authoritative state");
        }

        let cfg = config();
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());
        a.attach(None, false).expect("attach must succeed");
        (a, peer)
    }

    /// The two events that make a run exist and then ask for you.
    fn waiting_events(seq: u64, run: artm_core::RunId, pane: PaneId) -> Vec<Event> {
        vec![
            Event {
                seq,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane,
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: seq + 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Certain,
                    urgency: Urgency::High,
                    reason: Reason::ModelAsked,
                    duration_in_prev_ms: 10,
                }),
            },
        ]
    }

    /// One shell pane with no run in it: the `artm new` case.
    fn plain_shell() -> (Attachment<Loopback>, Peer, Grid) {
        let g = grid_with("the shell is here", Size::new(60, 39));
        let (a, p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        (a, p, g)
    }

    /// Attached with the mouse claimed by artm, which is what a selection
    /// needs: under the default `passthrough` the decoder leaves a mouse report
    /// alone and the bytes go to the pane, so no selection is possible and that
    /// is the point of the setting.
    fn attached_for_the_mouse(g: &Grid) -> (Attachment<Loopback>, Peer) {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("the offer must go out");
        let hello = peer.expect_one().expect("a Hello must arrive");
        peer.answer_hello(&hello, Features::daemon_default(), true, false)
            .expect("the peer must answer");
        client.settle().expect("the handshake must settle");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 1,
        })
        .expect("the peer must say Attached");
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(snap_of(g)) })
            .expect("authoritative state");

        let mut cfg = config();
        cfg.config.ui.mouse = artm_config::schema::MouseMode::Artm;
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());
        a.attach(None, false).expect("attach must succeed");
        (a, peer)
    }

    /// An SGR mouse report, in the encoding the client asks the terminal for.
    ///
    /// Screen coordinates, zero-based here and one-based on the wire, which is
    /// the off-by-one every mouse bug in a terminal client is made of.
    fn sgr(button: u16, col: u16, row: u16, press: bool) -> Vec<u8> {
        format!("\x1b[<{button};{};{}{}", col + 1, row + 1, if press { 'M' } else { 'm' })
            .into_bytes()
    }

    /// The absolute rows a batch of client messages asked for a window at.
    fn rows_asked_for(sent: &[ClientMsg]) -> Vec<i64> {
        sent.iter()
            .filter_map(|m| match m {
                ClientMsg::Scroll { to: ScrollTarget::Row(top), .. } => Some(*top),
                _ => None,
            })
            .collect()
    }

    fn drive(a: &mut Attachment<Loopback>, keys: &[&[u8]]) -> (Exit, NullBackend) {
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(keys);
        let exit = a.run(&mut driver, &mut backend).expect("the loop must not fail");
        (exit, backend)
    }

    // ------------------------------------------------ the pane's own modes

    /// The default is `auto`: at a shell prompt nothing has asked for the
    /// mouse, so **artm** takes it — which is what makes copy-on-select
    /// reachable without a setting.
    ///
    /// This test asserted the opposite until the default changed. The
    /// behaviour it was defending — not enabling tracking and then throwing
    /// the drags away — is still defended, by
    /// `a_pane_whose_child_asks_for_tracking_takes_the_mouse_back_under_auto`:
    /// what must never happen is tracking enabled by somebody who ignores the
    /// reports.
    #[test]
    fn a_pane_that_wants_no_mouse_leaves_the_selection_to_artm() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(
            backend.input_modes.contains(artm_grid::ModeFlags::MOUSE_DRAG),
            "artm takes the mouse while nothing else wants it: {:?}",
            backend.input_modes
        );
        assert!(a.artm_holds_the_mouse(), "and says so when asked");
    }

    /// And hands it straight back when a program asks, with no setting
    /// changed. This is the half of `auto` that `artm` mode cannot do.
    #[test]
    fn a_pane_whose_child_asks_for_tracking_takes_the_mouse_back_under_auto() {
        let mut g = Grid::new(Size::new(60, 39), Limits::tiny());
        g.feed(b"\x1b[?1002h\x1b[?1006h");
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(
            !a.artm_holds_the_mouse(),
            "a child that asked for the mouse has it, and artm must not also act on reports"
        );
    }

    /// `passthrough` is still available and still means what it meant.
    #[test]
    fn passthrough_leaves_the_terminals_own_selection_alone() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.mouse = artm_config::schema::MouseMode::Passthrough;
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(
            backend.input_modes,
            artm_grid::ModeFlags::empty(),
            "artm must not enable tracking it then throws away"
        );
        assert!(!a.artm_holds_the_mouse());
    }

    /// A program in the pane that asks for the mouse gets it.
    #[test]
    fn a_pane_whose_child_asks_for_tracking_has_it_re_emitted_to_the_real_terminal() {
        let mut g = Grid::new(Size::new(60, 39), Limits::tiny());
        // What vim writes when it takes the mouse: drag tracking in SGR.
        g.feed(b"\x1b[?1002h\x1b[?1006h");
        assert!(g.modes().contains(artm_grid::ModeFlags::MOUSE_DRAG), "the fixture must ask");

        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(backend.input_modes.contains(artm_grid::ModeFlags::MOUSE_DRAG));
        assert!(
            backend.input_modes.contains(artm_grid::ModeFlags::MOUSE_SGR),
            "and in the encoding it asked for: {:?}",
            backend.input_modes
        );
        assert_eq!(
            backend.mode_writes, 1,
            "one call per pass through the loop; eliding the repeat is the backend's job, \
             and `AnsiBackend::mode_sequences` is where that is tested"
        );
    }

    /// `ui.mouse = "off"` means off, whatever the child asks for.
    #[test]
    fn mouse_mode_off_refuses_the_childs_request() {
        let mut g = Grid::new(Size::new(60, 39), Limits::tiny());
        g.feed(b"\x1b[?1003h\x1b[?1006h");
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.mouse = artm_config::schema::MouseMode::Off;
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(backend.input_modes, artm_grid::ModeFlags::empty());
    }

    /// Application cursor keys: the re-encoder has to spell Up the way the
    /// child expects, and nothing told it until now.
    #[test]
    fn a_child_in_application_cursor_mode_changes_how_an_arrow_is_re_encoded() {
        let mut g = Grid::new(Size::new(60, 39), Limits::tiny());
        g.feed(b"\x1b[?1h");
        assert!(g.modes().contains(artm_grid::ModeFlags::APP_CURSOR_KEYS));
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("step");
        // The router's own encoding is what changed; `artm_term::encode` is
        // what it calls, so this asserts the two agree.
        assert_eq!(
            artm_term::encode(artm_config::Key::plain(artm_config::KeyCode::Up), true),
            b"\x1bOA".to_vec(),
            "DECCKM spells Up as SS3 A"
        );
    }

    // ----------------------------------------------------- nesting

    /// Outside artm there is nothing to nest inside, whatever the target.
    #[test]
    fn an_attach_from_outside_a_pane_is_never_refused_as_nesting() {
        assert_eq!(nesting_refusal(None, None), None);
        assert_eq!(nesting_refusal(Some("work"), None), None);
        // `spawn_shell` exports the empty string if the session it is spawning
        // into has already gone, and an empty name matches nothing.
        assert_eq!(nesting_refusal(None, Some("")), None);
        assert_eq!(nesting_refusal(None, Some("   ")), None);
    }

    /// The bug this check exists for: a bare `artm` typed in a pane.
    #[test]
    fn a_bare_attach_inside_a_pane_is_refused_with_the_session_and_the_way_out() {
        let refusal = nesting_refusal(None, Some("work")).expect("this must be refused");
        assert!(refusal.contains("\"work\""), "the session must be named: {refusal}");
        assert!(refusal.contains("artm ls"), "the way out must be named: {refusal}");
        assert!(refusal.contains("ARTM_SESSION"), "and the override: {refusal}");
    }

    /// Naming the session you are inside is the same mistake spelled out.
    #[test]
    fn attaching_by_name_to_the_session_the_terminal_is_a_pane_of_is_refused() {
        let refusal = nesting_refusal(Some("work"), Some("work")).expect("this must be refused");
        assert!(refusal.contains("artm attach work"), "the command must be quoted: {refusal}");
    }

    /// The legitimate case, and the reason the check takes a target at all: a
    /// session per worktree, jumped between from whichever one is open. Its
    /// panes are not this terminal, so there is no feedback edge to close.
    #[test]
    fn attaching_to_a_different_session_from_inside_a_pane_keeps_working() {
        assert_eq!(nesting_refusal(Some("review"), Some("work")), None);
    }

    /// Typing the name of a multiplexer must open something.
    #[test]
    fn a_daemon_with_no_sessions_gets_one_made_rather_than_a_sentence_about_artm_new() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, Features::daemon_default(), true, false).expect("answer");
        client.settle().expect("settle");

        peer.say(&DaemonMsg::SessionList(Vec::new())).expect("an empty daemon");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 1,
        })
        .expect("the session it made");

        let made = session_to_attach(
            &mut client,
            None,
            Some(std::path::Path::new("/tmp/project")),
            Size::new(60, 39),
        )
        .expect("a session must be created");
        assert_eq!(made, Some(SessionId::from_parts(1, 1)));

        let sent = peer.received().expect("decode");
        let created = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::CreateSession { name, cwd, size, .. } => {
                    Some((name.clone(), cwd.clone(), *size))
                }
                _ => None,
            })
            .expect("a CreateSession must have gone out");
        assert_eq!(created.0, None, "the daemon names it from its own template");
        assert_eq!(created.1.as_deref(), Some("/tmp/project"), "a multiplexer opens where you are");
        assert_eq!(created.2, Size::new(60, 39));
    }

    /// A daemon that has sessions is left to pick: its answer is the
    /// authoritative one and it may have changed since the listing.
    #[test]
    fn a_daemon_that_has_sessions_is_asked_for_none_in_particular() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, Features::daemon_default(), true, false).expect("answer");
        client.settle().expect("settle");

        let mut summary = snapshot(vec![pane(0, None)]).summary;
        summary.name = "work".to_owned();
        peer.say(&DaemonMsg::SessionList(vec![summary])).expect("say");

        let chosen = session_to_attach(&mut client, None, None, Size::new(60, 39))
            .expect("the listing must be enough");
        assert_eq!(chosen, None, "None means the daemon chooses, not that nothing was found");
        assert!(
            !peer
                .received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::CreateSession { .. })),
            "a daemon with a session must not be given another one"
        );
    }

    /// Asking for a name is asking for that name.
    #[test]
    fn a_named_session_that_does_not_exist_is_still_an_error() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, Features::daemon_default(), true, false).expect("answer");
        client.settle().expect("settle");
        peer.say(&DaemonMsg::SessionList(Vec::new())).expect("say");

        let err = session_to_attach(&mut client, Some("review"), None, Size::new(60, 39))
            .expect_err("a named session that is absent must not be silently replaced");
        assert!(err.to_string().contains("review"), "{err}");
        assert!(
            !peer
                .received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::CreateSession { .. })),
            "the name was the request; creating something else is the wrong kind of helpful"
        );
    }

    /// The whole point: what the daemon sent reaches the user's screen.
    #[test]
    fn a_snapshot_from_the_daemon_is_drawn_in_the_shell_pane() {
        let (mut a, mut peer, _g) = plain_shell();
        peer.close();
        let (exit, backend) = drive(&mut a, &[]);
        assert_eq!(exit, Exit::DaemonStopped);
        assert!(backend.frames > 0, "a frame must have been presented");
        let drawn = (0..SCREEN.rows).any(|r| a.painter().row_text(r).contains("the shell is here"));
        assert!(drawn, "the daemon's own content must appear on the composed screen");
    }

    #[test]
    fn attaching_adopts_the_layout_and_binds_the_shell_to_the_focused_pane() {
        let (a, _p, _g) = plain_shell();
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)));
        assert!(a.mirror().get(pane_id(0)).is_some_and(crate::mirror::PaneMirror::is_primed));
        assert_eq!(
            a.workbench().lease(),
            LeaseView::Nobody,
            "a pane with no run in it has nobody driving it, which is a fact and not a guess"
        );
    }

    #[test]
    fn attaching_subscribes_to_run_state_and_nothing_that_carries_cells() {
        let (_a, mut peer) = attached(vec![pane(0, None)], &[]);
        let sent = peer.received().expect("the peer must decode what was sent");
        let sub = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Subscribe(s) => Some(s),
                _ => None,
            })
            .expect("attach must subscribe: the roster is built from events and nothing else");
        assert!(sub.topics.contains(artm_proto::TopicSet::RUN));
        assert!(!sub.topics.contains(artm_proto::TopicSet::METRICS), "metrics are not run state");
    }

    /// The size the daemon is given is the *shell pane's*, not the terminal's.
    #[test]
    fn the_daemon_is_told_the_shell_panes_width_rather_than_the_terminals() {
        let (a, mut peer) = attached(vec![pane(0, None)], &[]);
        let sent = peer.received().expect("decode");
        let caps = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Attach { caps, .. } => Some(*caps),
                _ => None,
            })
            .expect("an Attach must have gone out");
        let shell = a.workbench().view_size(SCREEN).expect("the layout must fit this screen");
        assert_eq!(caps.size, shell);
        assert!(
            caps.size.cols < SCREEN.cols,
            "sending the full width would wrap the agent's shell at a column the user cannot see"
        );
    }

    /// Insert mode forwards the bytes the terminal wrote, unaltered.
    #[test]
    fn typing_reaches_the_bound_pane_byte_for_byte() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        let (exit, _b) = drive(&mut a, &[b"ls -la\r"]);
        assert_eq!(exit, Exit::Detached, "a terminal that went away is a detach");
        let sent = peer.received().expect("decode");
        let input = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Input { pane, bytes } => Some((*pane, bytes.clone())),
                _ => None,
            })
            .expect("typing must reach the daemon");
        assert_eq!(input.0, pane_id(0));
        assert_eq!(input.1, b"ls -la\r".to_vec(), "insert mode must not re-encode what was typed");
    }

    /// A pane whose shell has gone is answered by the client, once, with a way
    /// out — not by relaying the daemon's refusal on every keystroke.
    ///
    /// This is the tail of the nesting bug and outlives the fix for it: the
    /// session the user was left with had one pane, that pane's shell had
    /// exited, and `pane pane:0 has no child to type into (InvalidRequest)` was
    /// the entire status row from then on. The daemon's sentence was true; it
    /// just never said what to do.
    #[test]
    fn typing_into_a_pane_whose_shell_exited_says_so_and_sends_nothing() {
        let g = grid_with("the shell was here", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::PaneExit { pane: pane_id(0), code: Some(0), signal: None })
            .expect("the daemon reports a pane that exited");
        let _ = peer.received();
        let (_exit, _b) = drive(&mut a, &[b"echo hello\r"]);
        let sent = peer.received().expect("decode");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::Input { .. })),
            "input for a pane with no child is a refusal the client can make itself"
        );
        let status = a.note_text().to_owned();
        assert!(status.contains("nothing in it to type into"), "the state must be named: {status}");
        assert!(status.contains("exited"), "and why: {status}");
    }

    /// The status row speaks about the lease only when typing would be
    /// refused: nothing for a live pane, `read only` once its shell has gone.
    #[test]
    fn the_status_row_names_the_lease_only_when_typing_would_be_refused() {
        let g = grid_with("a shell", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let (_exit, _b) = drive(&mut a, &[]);
        let live = a.status_line();
        assert!(!live.contains("read only"), "typing works, so nothing to say: {live:?}");
        assert!(!live.contains("view:"), "and no standing lease words: {live:?}");
        assert!(!live.contains("type to take it"), "{live:?}");

        a.absorb(&DaemonMsg::PaneExit { pane: pane_id(0), code: Some(0), signal: None })
            .expect("the daemon reports a pane that exited");
        let gone = a.status_line();
        assert!(gone.contains("read only"), "keys will not reach it, so say so: {gone:?}");
    }

    /// A pane with an agent in it is a terminal with a program in it.
    ///
    /// This used to be a refusal, and the reason it is not one any more is the
    /// whole of the rewrite: an agent is a process reading its own pty, so a
    /// keystroke interleaves with nothing and answering an agent *is* typing.
    #[test]
    fn typing_into_a_pane_an_agent_owns_reaches_the_agent() {
        let run = artm_core::RunId::from_parts(1, 1);
        let g = grid_with("the agent is working", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, Some(run))], &[(pane_id(0), &g)]);
        let _ = peer.received();
        let (_exit, _b) = drive(&mut a, &[b"yes\r"]);
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { pane, .. } if *pane == pane_id(0))),
            "the agent's own terminal must receive it: {sent:?}"
        );
    }

    #[test]
    fn detaching_tells_the_daemon_and_leaves_the_runs_alone() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        // `<C-Space>` leaves insert mode, `d` is `client.detach`.
        let (exit, _b) = drive(&mut a, &[b"\x00", b"D"]);
        assert_eq!(exit, Exit::Detached);
        let sent = peer.received().expect("decode");
        assert!(sent.iter().any(|m| matches!(m, ClientMsg::Detach)));
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::KillSession { .. })),
            "detaching must never kill anything"
        );
        assert!(exit.describe().contains("keep going"));
    }

    /// A session that ended underneath the attachment says so on the way out.
    ///
    /// The whole point of the new variant: a client that exited silently here
    /// would replace the freeze with a second mystery — the terminal simply
    /// disappears and the user is told nothing about the shell they just
    /// exited, its status, or the project going with it.
    #[test]
    fn a_session_that_ended_under_the_client_is_named_on_the_way_out() {
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::DetachedBecause {
            reason: artm_proto::DetachReason::LastPaneExited {
                pane: pane_id(0),
                code: Some(0),
                signal: None,
            },
        })
        .expect("the peer must be able to say why");

        let (exit, _b) = drive(&mut a, &[]);

        assert_eq!(exit, Exit::LastPaneExited { pane: pane_id(0), code: Some(0) });
        let line = exit.describe();
        assert!(line.contains(&pane_id(0).to_string()), "name the pane: {line}");
        assert!(line.contains("(0)"), "name its exit code: {line}");
        assert!(line.contains("project ended"), "say that the project went with it: {line}");
    }

    /// A kill from another client is still a kill, however it is worded.
    #[test]
    fn a_reasoned_detach_for_a_kill_is_the_same_exit_as_a_kill() {
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::DetachedBecause { reason: artm_proto::DetachReason::SessionKilled })
            .expect("say");
        let (exit, _b) = drive(&mut a, &[]);
        assert_eq!(exit, Exit::SessionKilled);
    }

    #[test]
    fn a_daemon_that_hangs_up_ends_the_loop_rather_than_spinning() {
        let (mut a, mut peer, _g) = plain_shell();
        peer.close();
        let (exit, _b) = drive(&mut a, &[]);
        assert_eq!(exit, Exit::DaemonStopped);
    }

    /// A terminal whose size changed must reach the daemon as a resize.
    #[test]
    fn a_resized_terminal_sends_the_new_shell_size() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        driver.size = Some(Size::new(200, 50));
        let _ = a.run(&mut driver, &mut backend).expect("the loop must not fail");
        let sent = peer.received().expect("decode");
        let size = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Resize { size } => Some(*size),
                _ => None,
            })
            .expect("a resize must reach the daemon");
        assert_eq!(size, a.workbench().view_size(Size::new(200, 50)).expect("fits"));
    }

    /// A gap in the delta sequence is routine traffic with one right answer.
    #[test]
    fn a_delta_that_does_not_match_its_base_asks_for_a_snapshot_instead_of_being_applied() {
        let (mut a, mut peer, g) = plain_shell();
        let _ = peer.received();
        // A delta whose base is a sequence this grid never had.
        let mut other = grid_with("elsewhere", g.size());
        other.feed(b"more");
        let mut delta = other.take_delta();
        delta.base_seq = 9999;
        peer.say(&DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane_id(0), delta)],
            focus: pane_id(0),
        })
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[]);
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::RequestSnapshot { .. })),
            "a diverged pane must be resynced, not drawn from a grid known to be wrong"
        );
    }

    /// Asked once, not once per message: a pane waiting for its snapshot
    /// refuses every delta after the first gap, and each of those used to send
    /// another `RequestSnapshot` — load, exactly while the daemon is shedding
    /// it. The snapshot's arrival is what lets the next gap ask again.
    #[test]
    fn a_resync_is_not_asked_again_while_one_is_outstanding() {
        let (mut a, mut peer, g) = plain_shell();
        let _ = peer.received();
        let gap = || {
            let mut other = grid_with("elsewhere", g.size());
            other.feed(b"more");
            let mut delta = other.take_delta();
            delta.base_seq = 9999;
            DaemonMsg::FrameDelta { epoch: 1, panes: vec![(pane_id(0), delta)], focus: pane_id(0) }
        };
        for _ in 0..4 {
            peer.say(&gap()).expect("say");
        }
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let resyncs = |sent: &[ClientMsg]| {
            sent.iter().filter(|m| matches!(m, ClientMsg::RequestSnapshot { .. })).count()
        };
        assert_eq!(resyncs(&peer.received().expect("decode")), 1);

        peer.say(&DaemonMsg::Snapshot {
            pane: pane_id(0),
            grid: Box::new(g.snapshot(artm_core::Region::viewport(g.size()))),
        })
        .expect("say");
        peer.say(&gap()).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert_eq!(resyncs(&peer.received().expect("decode")), 1, "the next gap asks again");
    }

    /// The product's central gesture: jump to whatever is waiting.
    #[test]
    fn focus_next_awaiting_points_the_agent_pane_at_the_run_that_wants_you() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(1),
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Certain,
                    urgency: Urgency::Normal,
                    reason: Reason::ModelAsked,
                    duration_in_prev_ms: 10,
                }),
            },
        ]))
        .expect("say");
        // `<C-Space> n` from insert mode: the one-shot prefix, which is what
        // this gesture costs now. In normal mode it is `<Space> n`.
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"n"]);
        assert_eq!(
            a.tree().selected_agent(),
            Some(run),
            "the cursor must land on the run that is waiting"
        );
        assert_eq!(
            a.workbench().view_pane(),
            Some(pane_id(1)),
            "and the view must follow the cursor"
        );
        assert_eq!(a.workbench().focus(), PaneRole::View, "with focus in the pane that asked");
        // On the view's own frame, in words, and not repeated on the status
        // row beneath it.
        let title = a.view_title().expect("the view shows the run");
        assert!(
            title.contains("fix") && title.contains(" · waiting"),
            "the view is titled after the run it shows: {title:?}"
        );
        assert!(!title.contains("awaiting_input"), "in English: {title:?}");
        assert!(!a.status_line().contains("fix"), "and once: {}", a.status_line());
        assert_eq!(
            a.workbench().lease(),
            LeaseView::Blocked,
            "a run that said it is waiting has left the pane free to answer in"
        );
        assert!(a.workbench().lease().could_claim(), "so typing may take it");
    }

    /// The status row used to carry the selected run's name and state as a
    /// fallback for a run the view was not showing, and "selected" fell back
    /// to the last run the cursor had passed. So with the cursor on a shell
    /// the row said `price-format finished`, which reads as a description of
    /// the shell. The view's title says what is selected now; the row says
    /// nothing about a run the cursor has left.
    #[test]
    fn the_status_row_does_not_name_a_run_the_cursor_has_left() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(1),
                    label: Some("price-format".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::Finished,
                    confidence: Confidence::Certain,
                    urgency: Urgency::Normal,
                    reason: Reason::HarnessReported { detail: None },
                    duration_in_prev_ms: 10,
                }),
            },
        ]))
        .expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");

        a.tree.select_agent(run);
        a.follow_selection();
        a.tree.select(crate::tree::Node::Terminal(pane_id(0)));
        a.follow_selection();
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)), "the view is the shell");
        let status = a.status_line();
        assert!(!status.contains("price-format"), "the row names a run it left: {status}");
    }

    // ------------------------------------------- an agent started in a shell

    /// Step the loop without letting it detach: the wire, each key in turn,
    /// and the wire again. `drive` runs a script out, and an exhausted script
    /// is a terminal that went away.
    fn step_keys(a: &mut Attachment<Loopback>, keys: &[&[u8]]) {
        let mut backend = NullBackend::new(SCREEN);
        let mut wire = Scripted::wire_only();
        assert_eq!(a.step(&mut wire, &mut backend).expect("a pass"), None);
        for key in keys {
            let mut one = Scripted::new(&[key]);
            assert_eq!(a.step(&mut one, &mut backend).expect("a pass"), None);
        }
        assert_eq!(a.step(&mut wire, &mut backend).expect("a pass"), None);
    }

    /// A shell in a project the sidebar draws, with the cursor on it.
    fn shell_in_a_project() -> (Attachment<Loopback>, Peer) {
        let (mut a, peer, _g) = plain_shell();
        a.set_spaces(&[SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary }]);
        step_keys(&mut a, &[]);
        assert_eq!(a.tree().cursor(), Some(crate::tree::Node::Terminal(pane_id(0))));
        (a, peer)
    }

    /// The snapshot a daemon sends once the shell in pane 0 has run an agent:
    /// pane 0 is the agent's, and pane 1 is the fresh shell holding its slot.
    fn moved_out(run: artm_core::RunId) -> DaemonMsg {
        let mut snap = snapshot(vec![pane(1, None), pane(0, Some(run))]);
        snap.focus = pane_id(1);
        DaemonMsg::Attached { session: Box::new(snap), epoch: 2 }
    }

    fn state(seq: u64, run: artm_core::RunId, from: TaskState, to: TaskState) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from,
                to,
                confidence: Confidence::Certain,
                urgency: Urgency::Normal,
                reason: Reason::HarnessReported { detail: None },
                duration_in_prev_ms: 10,
            }),
        }
    }

    /// `claude` at the prompt: the cursor goes with it to its new row, rather
    /// than being dropped because the shell row it was on has changed kind.
    #[test]
    fn the_cursor_follows_a_shell_that_became_an_agent() {
        let run = artm_core::RunId::from_parts(3, 1);
        let (mut a, mut peer) = shell_in_a_project();
        peer.say(&moved_out(run)).expect("say");
        step_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(run));
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)), "the view is on the agent");
    }

    /// The message sent is when the agent steps aside, for one that reports
    /// nothing: the Enter is all the client has.
    #[test]
    fn an_enter_to_an_agent_that_reports_nothing_puts_the_view_back_on_the_shell() {
        let run = artm_core::RunId::from_parts(3, 1);
        let (mut a, mut peer) = shell_in_a_project();
        peer.say(&moved_out(run)).expect("say");
        step_keys(&mut a, &[b"fix the tests\r"]);
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { pane, .. } if *pane == pane_id(0))),
            "the message reached the agent first: {sent:?}"
        );
        assert_eq!(a.tree().selected_agent(), None);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)), "and the view is on the shell");
    }

    /// One that reports is believed: an Enter that started nothing (a
    /// `/command`) leaves you there, and its `Working` is what moves you.
    #[test]
    fn an_agent_that_reports_steps_aside_when_it_says_it_is_working() {
        let run = artm_core::RunId::from_parts(3, 1);
        let (mut a, mut peer) = shell_in_a_project();
        peer.say(&moved_out(run)).expect("say");
        peer.say(&DaemonMsg::Events(vec![state(
            1,
            run,
            TaskState::Starting,
            TaskState::AwaitingInput,
        )]))
        .expect("say");
        step_keys(&mut a, &[b"/model\r"]);
        assert_eq!(a.tree().selected_agent(), Some(run), "nothing said it started working");

        step_keys(&mut a, &[b"fix the tests\r"]);
        assert_eq!(a.tree().selected_agent(), Some(run), "not until it says so");
        peer.say(&DaemonMsg::Events(vec![state(
            2,
            run,
            TaskState::AwaitingInput,
            TaskState::Working,
        )]))
        .expect("say");
        step_keys(&mut a, &[]);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)), "now it is on the shell");
    }

    #[test]
    fn swap_goes_from_the_shell_to_the_agent_and_back() {
        let run = artm_core::RunId::from_parts(3, 1);
        let (mut a, mut peer) = shell_in_a_project();
        peer.say(&moved_out(run)).expect("say");
        step_keys(&mut a, &[b"go\r"]);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)));

        step_keys(&mut a, &[b"\x00", b";"]);
        assert_eq!(a.tree().selected_agent(), Some(run), "to the agent");
        step_keys(&mut a, &[b"\x00", b";"]);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)), "and back to the shell");
    }

    /// The agent exited and the daemon closed its pane: its row goes, and
    /// the view is on the shell rather than on nothing.
    #[test]
    fn an_agent_whose_pane_closed_leaves_the_sidebar_and_the_view_goes_to_the_shell() {
        let run = artm_core::RunId::from_parts(3, 1);
        let (mut a, mut peer) = shell_in_a_project();
        peer.say(&moved_out(run)).expect("say");
        step_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(run));

        let mut after = snapshot(vec![pane(1, None)]);
        after.focus = pane_id(1);
        peer.say(&DaemonMsg::Attached { session: Box::new(after), epoch: 3 }).expect("say");
        step_keys(&mut a, &[]);
        assert!(a.roster().get(run).is_none(), "the row is gone");
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)));
    }

    // ------------------------------------------------- `}` and `{`

    fn with_worktree(
        run: artm_core::RunId,
        worktree: Option<artm_core::WorktreeId>,
    ) -> artm_proto::AgentSummary {
        artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane: pane_id(1),
            run,
            label: Some("fix".to_owned()),
            harness: None,
            state: TaskState::Working,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree,
        }
    }

    fn wt(n: u32) -> artm_core::WorktreeId {
        <artm_core::WorktreeId as artm_core::Key>::from_parts(n, 1)
    }

    /// The case the keys spend most of their life in today: a run in the
    /// session's own folder, which is not a worktree. The cursor must not move
    /// and the client must say what is actually true, rather than reporting
    /// that nothing has changed -- which would be a claim about the agents when
    /// the fact is that artm has nothing to look in.
    #[test]
    fn next_changed_with_nothing_in_a_worktree_says_so_and_leaves_the_cursor_alone() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, None)])).expect("say");
        let (_exit, _b) = drive(&mut a, &[]);

        a.action("agent.next_changed", 1).expect("the action must not fail");
        assert_eq!(a.tree().selected_agent(), None, "there was nowhere to go");
        assert!(a.note_text().contains("no agent is working in a worktree"), "{:?}", a.note_text());
    }

    /// A worktree exists and nobody has sampled it. Still no movement -- and a
    /// *different* sentence, because "nobody has looked" and "there is nothing
    /// there" are the two things this mechanism exists to keep apart.
    #[test]
    fn next_changed_with_nothing_sampled_yet_says_nobody_has_looked() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, Some(wt(1)))])).expect("say");
        let (_exit, _b) = drive(&mut a, &[]);

        a.action("agent.next_changed", 1).expect("the action must not fail");
        assert_eq!(a.tree().selected_agent(), None);
        assert!(
            a.note_text().contains("looked at yet") || a.note_text().contains("does not report"),
            "{:?}",
            a.note_text()
        );

        // And once a sample says the worktree is clean, the sentence changes
        // again: there is now an answer, and it is that there is nothing to go
        // to.
        a.absorb(&DaemonMsg::WorktreeChanges(vec![artm_proto::WorktreeChanged {
            worktree: wt(1),
            uncommitted: 0,
            commits: 0,
        }]))
        .expect("absorb");
        a.action("agent.next_changed", 1).expect("the action must not fail");
        assert_eq!(a.tree().selected_agent(), None);
        assert!(a.note_text().contains("nothing has changed"), "{:?}", a.note_text());
    }

    /// And the movement itself: the same landing as `<C-Space> n`, because it is
    /// the same gesture pointed at a different question.
    #[test]
    fn next_changed_lands_the_cursor_and_the_view_on_the_agent_that_did_something() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, Some(wt(1)))])).expect("say");
        peer.say(&DaemonMsg::WorktreeChanges(vec![artm_proto::WorktreeChanged {
            worktree: wt(1),
            uncommitted: 2,
            commits: 1,
        }]))
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[]);

        a.action("agent.next_changed", 1).expect("the action must not fail");
        assert_eq!(a.tree().selected_agent(), Some(run));
        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)), "the view follows the cursor");
        assert_eq!(a.workbench().focus(), PaneRole::View);
    }

    /// Nothing pushes a working-tree change, so the client has to ask. If this
    /// regresses the sidebar is correct exactly once, at attach, and then goes
    /// stale.
    #[test]
    fn the_client_asks_which_worktrees_have_changes_exactly_once_per_interval() {
        let (mut a, mut peer, _g) = plain_shell();
        let (_exit, _b) = drive(&mut a, &[]);
        let sent = peer.received().expect("decode");
        let asks = sent.iter().filter(|m| matches!(m, ClientMsg::ListWorktreeChanges)).count();
        assert_eq!(asks, 1, "one ask per `CHANGES_POLL`, not one per pass: {sent:?}");
    }

    // ------------------------------------------------------------ the clock

    /// The reference's own test name, and the whole argument
    /// ([herdr-review.md](../../../herdr-review.md) §3.11): a deadline is the
    /// **minimum** of the current and the requested, and an arriving event does
    /// not push it out. The failure it prevents is "the UI stops updating while
    /// input keeps arriving", which for a harness is an agent streaming output
    /// — so a held transition would come due only once the noise stopped,
    /// which is exactly when nobody needed it any more.
    #[test]
    fn incoming_events_do_not_postpone_timer_deadline() {
        let t0 = Instant::now();
        let soon = t0 + Duration::from_millis(100);
        let later = t0 + Duration::from_millis(900);

        let mut timer = Timer::default();
        assert_eq!(timer.deadline(), None);
        timer.request(later);
        timer.request(soon);
        assert_eq!(timer.deadline(), Some(soon), "the minimum wins whichever order it arrives in");
        timer.request(later);
        assert_eq!(timer.deadline(), Some(soon), "and a later request moves nothing");

        // The wait is bounded by the loop's own ceiling and floors at zero, so
        // a deadline already past runs the next pass rather than sleeping
        // through it.
        assert_eq!(timer.wait(t0, IDLE_TICK), Duration::from_millis(100).min(IDLE_TICK));
        assert_eq!(timer.wait(later, IDLE_TICK), Duration::ZERO);
        assert_eq!(Timer::default().wait(t0, IDLE_TICK), IDLE_TICK, "no deadline, no hurry");

        // And the thing that actually matters: absorbing a run's worth of
        // chatter must leave a parked transition's deadline where it was.
        let run = artm_core::RunId::from_parts(5, 1);
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::Events(vec![Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run,
                pane: pane_id(0),
                label: Some("noisy".to_owned()),
                worktree: None,
            }),
        }]))
        .expect("say");
        peer.say(&DaemonMsg::Events(vec![quiesced(2, run)])).expect("say");
        let (_exit, _b) = drive(&mut a, &[]);
        let parked = a.wake.deadline().expect("the damped transition set a deadline");
        for seq in 3..20 {
            a.absorb(&DaemonMsg::Events(vec![Event {
                seq,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Metrics {
                    run,
                    cpu_pct: 1.0,
                    cpu_ewma: 1.0,
                    rss_bytes: 1,
                    children: 0,
                    out_bytes: 1,
                    idle_ms: 0,
                }),
            }]))
            .expect("absorb");
        }
        assert_eq!(a.wake.deadline(), Some(parked), "an agent talking does not defer the deadline");
    }

    /// A `Working → Idle` whose only evidence is that nothing happened.
    fn quiesced(seq: u64, run: artm_core::RunId) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from: artm_core::TaskState::Working,
                to: artm_core::TaskState::Idle,
                confidence: artm_core::Confidence::Certain,
                reason: artm_proto::Reason::Quiescence { idle_ms: 2000 },
                duration_in_prev_ms: 10,
                urgency: artm_core::Urgency::Low,
            }),
        }
    }

    /// §3.3's second rule, where it actually bites: **the status row is
    /// recomputed from live state on every render and never from a queued
    /// event.** A transition that is being held is not state yet, so it is not
    /// on the row; once the loop settles it, it is — and it got there by
    /// becoming the roster's own state, not by being replayed onto a line.
    #[test]
    fn the_status_row_follows_the_roster_and_not_the_transition_being_held() {
        let run = artm_core::RunId::from_parts(5, 1);
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::Events(vec![Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run,
                pane: pane_id(0),
                label: Some("thinking".to_owned()),
                worktree: None,
            }),
        }]))
        .expect("say");
        peer.say(&DaemonMsg::Events(vec![Event {
            seq: 2,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from: artm_core::TaskState::Starting,
                to: artm_core::TaskState::Working,
                confidence: artm_core::Confidence::Certain,
                reason: artm_proto::Reason::HarnessReported { detail: None },
                duration_in_prev_ms: 1,
                urgency: artm_core::Urgency::Low,
            }),
        }]))
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[]);
        let working = a.status_line();
        let going = format!("{} 1", TaskState::Working.glyph());
        assert!(working.contains(&going), "one run is going: {working:?}");

        a.absorb(&DaemonMsg::Events(vec![quiesced(3, run)])).expect("absorb");
        a.settle_states();
        assert_eq!(
            a.status_line(),
            working,
            "a held transition must not reach the row: {:?}",
            a.status_line()
        );
        assert!(a.wake.deadline().is_some(), "and the loop knows to come back for it");

        // Wind the clock past the deadline the only honest way a test can:
        // ask the roster to settle as of a moment after it.
        let due = a.roster.next_deadline().expect("a deadline");
        assert!(a.roster.settle(due), "the deadline publishes it");
        assert!(
            !a.status_line().contains(&going),
            "and once it lands the row says so: {:?}",
            a.status_line()
        );
    }

    /// The row that says **where an agent's work is** cannot be drawn without
    /// the inventory, and this loop did not ask for it at all. A baseline, not
    /// a repair: a client that waited for an agent to appear in an unknown
    /// worktree would draw the row's most interesting field blank at exactly
    /// the moment the row appeared.
    #[test]
    fn the_attach_loop_asks_for_the_worktree_inventory_as_a_baseline() {
        let (mut a, mut peer, _g) = plain_shell();
        let (_exit, _b) = drive(&mut a, &[]);
        let sent = peer.received().expect("decode");
        assert_eq!(
            sent.iter().filter(|m| matches!(m, ClientMsg::ListWorktrees)).count(),
            1,
            "once, before anything has turned up to need it: {sent:?}"
        );
    }

    /// And the answer reaches the row. `RosterEntry::worktree` is only an id;
    /// the branch is on `WorktreeSummary` and nowhere else, so without the
    /// absorb the second line is never drawn however many inventories arrive.
    #[test]
    fn an_absorbed_inventory_puts_the_branch_on_the_agents_row() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, Some(wt(1)))])).expect("say");
        peer.say(&DaemonMsg::WorktreeList {
            worktrees: vec![artm_proto::WorktreeSummary {
                id: wt(1),
                path: "/src/wt/fix".to_owned(),
                repo: "/src/artm".to_owned(),
                branch: Some("artm/fix-1".to_owned()),
                created_by_artm: true,
                in_use_by: 1,
            }],
            removal: None,
        })
        .expect("say");
        a.set_spaces(&[snapshot(Vec::new()).summary]);
        let (_exit, _b) = drive(&mut a, &[]);

        let rows = a.tree().render(&a.tree_view(), 44, 20);
        assert!(
            rows.iter().any(|r| r.contains("artm/fix-1")),
            "the branch is where the work is: {rows:?}"
        );
    }

    /// Focus clears an unread finish, and focus here is the sidebar's cursor —
    /// the one answer to "which agent are you looking at". If this regresses,
    /// every finished agent shouts for attention forever.
    #[test]
    fn looking_at_a_finished_agent_clears_its_unread_mark() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, None)])).expect("say");
        peer.say(&DaemonMsg::Events(vec![Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Finished {
                run,
                code: Some(0),
                signal: None,
                outcome: artm_core::OutcomeClass::Success,
                duration_ms: 1,
                worktree_dirty: false,
            }),
        }]))
        .expect("say");
        a.set_spaces(&[snapshot(Vec::new()).summary]);
        let (_exit, _b) = drive(&mut a, &[]);
        assert!(!a.roster.is_seen(run), "nobody has looked at it yet");

        // A finish does not drag the cursor — `follow_selection` moves it for
        // a state that *wants* the user and `Finished` is not one — so the look
        // is the user's, here the cursor landing on the row.
        a.tree.select_agent(run);
        a.needs_paint = true;
        let (_exit, _b) = drive(&mut a, &[]);
        assert!(a.roster.is_seen(run), "the frame that drew it is the look");
    }

    // ------------------------------------------------------- the new panes

    /// What a reattach is supposed to answer without detaching to ask it.
    #[test]
    fn the_sidebar_lists_every_project_and_marks_the_one_you_are_in() {
        let g = grid_with("the shell is here", Size::new(48, 39));
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.set_spaces(&[
            SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary {
                id: SessionId::from_parts(2, 1),
                name: "review".to_owned(),
                ..snapshot(Vec::new()).summary
            },
        ]);
        let (_exit, _b) = drive(&mut a, &[]);

        let rect = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        let rows: Vec<String> = (0..rect.h)
            .map(|r| {
                a.painter()
                    .row_text(rect.y + r)
                    .chars()
                    .skip(usize::from(rect.x))
                    .take(usize::from(rect.w))
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        // The pane names itself on its frame's top edge now, so the first row
        // of its content is the first row of the tree.
        assert!(rows[0].contains("work"), "the attached project leads: {rows:?}");
        assert!(
            a.status_line().trim_end().ends_with("work"),
            "and the status row's right edge names the one you are in: {}",
            a.status_line()
        );
        assert!(rows.iter().any(|r| r.contains("review")), "the other project too: {rows:?}");
    }

    /// A batch that leaves one fact missing asks for that one listing, once:
    /// not all four every time any predicate fired, not again on every batch
    /// while the answer is in flight, and not at all once the daemon has
    /// answered without it.
    #[test]
    fn an_event_batch_asks_only_for_the_missing_listing_and_only_once() {
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let _ = peer.received();
        let mut backend = NullBackend::new(SCREEN);
        let started = |seq: u64, n: u32| Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started {
                run: artm_core::RunId::from_parts(n, 1),
                pane: artm_core::PaneId::from_parts(40 + n, 1),
                label: None,
                worktree: None,
            }),
        };
        let listings = |sent: &[ClientMsg]| -> Vec<&'static str> {
            sent.iter()
                .filter_map(|m| match m {
                    ClientMsg::ListSessions => Some("sessions"),
                    ClientMsg::ListSessionPaths => Some("paths"),
                    ClientMsg::ListAgents => Some("agents"),
                    ClientMsg::ListWorktrees => Some("worktrees"),
                    _ => None,
                })
                .collect()
        };

        // The attach's own baseline is still outstanding, and that alone
        // must hold the next ask back; answer it first.
        peer.say(&DaemonMsg::Events(vec![started(1, 6)])).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert_eq!(listings(&peer.received().expect("decode")), Vec::<&str>::new());
        peer.say(&DaemonMsg::AgentList(Vec::new())).expect("say");
        peer.say(&DaemonMsg::Events(vec![started(1, 7)])).expect("say");
        peer.say(&DaemonMsg::Events(vec![started(2, 8)])).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert_eq!(listings(&peer.received().expect("decode")), vec!["agents"]);

        // Answered without either run: they are known to be absent.
        peer.say(&DaemonMsg::AgentList(Vec::new())).expect("say");
        peer.say(&DaemonMsg::Events(vec![started(3, 7)])).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert_eq!(listings(&peer.received().expect("decode")), Vec::<&str>::new());
    }

    /// The spaces pane labels a space by its folder, and the folder comes from
    /// a message the client asks for and absorbs whenever the answer turns up.
    #[test]
    fn the_client_asks_for_the_session_folders_and_relabels_the_spaces_with_them() {
        let g = grid_with("the shell is here", Size::new(48, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.set_spaces(&[SessionSummary {
            name: "topic-branch".to_owned(),
            ..snapshot(Vec::new()).summary
        }]);

        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::ListSessionPaths)),
            "attaching must ask which folder each session is in: {sent:?}"
        );

        peer.say(&DaemonMsg::SessionPaths(vec![artm_proto::SessionPath {
            session: SessionId::from_parts(1, 1),
            cwd: "/home/fey/Programming/artm".to_owned(),
        }]))
        .expect("say");
        // Two steps, not `drive`: a step paints *before* it reads the socket,
        // so the frame carrying what this one absorbs is the next one's.
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        let _ = a.step(&mut driver, &mut backend).expect("a step must not fail");
        assert_eq!(
            a.spaces().entries().next().map(|s| s.label().to_owned()),
            Some("artm".to_owned()),
            "the reply must have been absorbed"
        );
        let _ = a.step(&mut driver, &mut backend).expect("a step must not fail");
        let rect = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        // The first row of the content, which is the first row of the tree: the
        // pane's name is on its frame now rather than on its first line.
        let row = a
            .painter()
            .row_text(rect.y)
            .chars()
            .skip(usize::from(rect.x))
            .take(usize::from(rect.w))
            .collect::<String>();
        assert!(row.contains("artm"), "the folder is the label: {row:?}");
        assert!(!row.contains("topic-branch"), "and the session's name is not: {row:?}");
    }

    /// The pane that made this layout worth changing: an agent waiting on you
    /// gets answered in its own pane, at the shell's width, and the shell is
    /// still there when you are done.
    #[test]
    fn typing_into_the_agent_pane_reaches_the_runs_pane_and_leaves_the_shell_alone() {
        let run = artm_core::RunId::from_parts(7, 1);
        let shell = grid_with("$ ", Size::new(48, 39));
        let agent = grid_with("> Apply the patch? [y/n]", Size::new(48, 39));
        let (mut a, mut peer) = attached(
            vec![pane(0, None), pane(1, Some(run))],
            &[(pane_id(0), &shell), (pane_id(1), &agent)],
        );
        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(1),
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Certain,
                    urgency: Urgency::Normal,
                    reason: Reason::ModelAsked,
                    duration_in_prev_ms: 10,
                }),
            },
        ]))
        .expect("say");
        // The inventory, which is what tells the client this agent is a child
        // in a pane rather than a run the daemon drives — and so whether a
        // keystroke can reach it at all.
        peer.say(&DaemonMsg::AgentList(vec![artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane: pane_id(1),
            run,
            label: Some("fix".to_owned()),
            harness: Some("claude".to_owned()),
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]))
        .expect("say");
        // `<C-Space> n` to jump, then the answer.
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"n", b"y"]);

        let sent = peer.received().expect("decode");
        let typed: Vec<&PaneId> = sent
            .iter()
            .filter_map(|m| match m {
                ClientMsg::Input { pane, bytes } if bytes == b"y" => Some(pane),
                _ => None,
            })
            .collect();
        assert_eq!(typed, vec![&pane_id(1)], "the answer goes to the run's pane: {sent:?}");
        assert_eq!(
            a.tree().selected_agent(),
            Some(run),
            "and the cursor is on the agent that was answered"
        );
    }

    /// A maybe changes how an agent is *drawn*, never whether its terminal
    /// takes typing.
    ///
    /// The confidence rule is about artm not acting on a guess. A person
    /// typing into a pane is not artm acting: the pane holds a live process,
    /// the keystrokes are theirs, and refusing them would be artm acting on the
    /// guess in the other direction. What the uncertainty must still cost is
    /// the lease's *claim* — the header says "idle", not "waiting on you",
    /// because artm has not been told it is.
    #[test]
    fn an_uncertainly_waiting_run_is_typeable_but_not_announced_as_waiting() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("> ?", Size::new(48, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(1), &g)]);
        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(1),
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Low,
                    urgency: Urgency::Normal,
                    reason: Reason::ModelAsked,
                    duration_in_prev_ms: 10,
                }),
            },
        ]))
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"n", b"y"]);

        assert_eq!(a.workbench().view_pane(), Some(pane_id(1)), "the pane is still shown");
        assert_eq!(
            a.workbench().lease(),
            LeaseView::Mine,
            "the person typed into a live terminal, which is theirs to do"
        );
        assert!(
            !a.status_line().contains("waiting on you"),
            "but artm must not announce a maybe as a certainty: {}",
            a.status_line()
        );
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { bytes, .. } if bytes == b"y")),
            "and the keystrokes reached the pane: {sent:?}"
        );
    }

    /// **artm never moves the view by itself** — the user's decision of
    /// 2026-12-28. An agent that starts waiting is counted on the status row
    /// and marked in the sidebar, and the screen you are reading stays put.
    #[test]
    fn a_newly_waiting_agent_does_not_move_the_cursor() {
        let first = artm_core::RunId::from_parts(1, 1);
        let second = artm_core::RunId::from_parts(2, 1);
        let g = grid_with("$ ", Size::new(48, 39));
        let (mut a, mut peer) = attached(
            vec![pane(0, None), pane(1, Some(first)), pane(2, Some(second))],
            &[(pane_id(0), &g)],
        );
        assert_eq!(a.tree().cursor(), Some(crate::tree::Node::Terminal(pane_id(0))));
        peer.say(&DaemonMsg::Events(waiting_events(1, first, pane_id(1)))).expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(
            a.tree().cursor(),
            Some(crate::tree::Node::Terminal(pane_id(0))),
            "an agent that starts waiting does not take the cursor"
        );
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)));
        peer.say(&DaemonMsg::Events(waiting_events(3, second, pane_id(2)))).expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)), "nor does a second one");
        assert!(a.status_line().contains("inbox 2"), "but both are counted: {}", a.status_line());
    }

    /// An attach is *placed* once: on the oldest thing in the project that
    /// needs you, as soon as the listing that says what is waiting arrives —
    /// and never again after that.
    #[test]
    fn an_attach_opens_on_the_oldest_waiting_agent_and_then_stays_put() {
        let old = artm_core::RunId::from_parts(7, 1);
        let new = artm_core::RunId::from_parts(8, 1);
        let late = artm_core::RunId::from_parts(9, 1);
        let g = grid_with("$ ", Size::new(48, 39));
        let (mut a, mut peer) = attached(
            vec![pane(0, None), pane(1, Some(new)), pane(2, Some(old)), pane(3, Some(late))],
            &[(pane_id(0), &g)],
        );
        assert_eq!(
            a.tree().cursor(),
            Some(crate::tree::Node::Terminal(pane_id(0))),
            "before anything says what is waiting, an attach opens on the session's focus"
        );
        let listed = |run: RunId, pane: PaneId| artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane,
            run,
            label: None,
            harness: None,
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        };
        peer.say(&DaemonMsg::AgentList(vec![listed(new, pane_id(1)), listed(old, pane_id(2))]))
            .expect("say");
        peer.say(&DaemonMsg::AgentNotes(vec![
            artm_proto::AgentNote { run: new, state_since_ms: 2_000, note: None },
            artm_proto::AgentNote { run: old, state_since_ms: 1_000, note: None },
        ]))
        .expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(old), "the one that has waited longest");

        peer.say(&DaemonMsg::Events(waiting_events(5, late, pane_id(3)))).expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(old), "the placement is over");
    }

    /// Step the loop through `keys`, one read each, and then once more for
    /// the wire — without running it to the end of its input, which is a
    /// detach.
    fn pump_keys(a: &mut Attachment<Loopback>, keys: &[&[u8]]) {
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(keys);
        for _ in 0..keys.len() {
            let _ = a.step(&mut driver, &mut backend).expect("step");
        }
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
    }

    /// One run entering a state at `ts_ms`, as the daemon would say it.
    fn state_at(seq: u64, ts_ms: u64, run: RunId, to: TaskState) -> Event {
        Event {
            seq,
            ts_ms,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from: TaskState::Working,
                to,
                confidence: Confidence::Certain,
                urgency: Urgency::Normal,
                reason: Reason::ModelAsked,
                duration_in_prev_ms: 1,
            }),
        }
    }

    fn started_at(seq: u64, run: RunId, pane: PaneId) -> Event {
        Event {
            seq,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started { run, pane, label: None, worktree: None }),
        }
    }

    /// `n` walks the inbox oldest first, whatever kind of thing each item is;
    /// a finish leaves once it has been looked at, a question stays; and `N`
    /// goes back to where the last `n` came from.
    #[test]
    fn n_walks_the_inbox_oldest_first_and_capital_n_goes_back() {
        let (asks, stalls, fails) =
            (RunId::from_parts(1, 1), RunId::from_parts(2, 1), RunId::from_parts(3, 1));
        let g = grid_with("$ ", Size::new(48, 39));
        let (mut a, mut peer) = attached(
            vec![pane(0, None), pane(1, Some(asks)), pane(2, Some(stalls)), pane(3, Some(fails))],
            &[(pane_id(0), &g)],
        );
        peer.say(&DaemonMsg::Events(vec![
            started_at(1, asks, pane_id(1)),
            started_at(2, stalls, pane_id(2)),
            started_at(3, fails, pane_id(3)),
            state_at(4, 300, asks, TaskState::AwaitingInput),
            state_at(5, 100, fails, TaskState::Failed),
            state_at(6, 200, stalls, TaskState::Stalled),
        ]))
        .expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.roster.inbox(), vec![fails, stalls, asks], "by when each entered");
        assert!(a.status_line().contains("inbox 3"), "{}", a.status_line());

        let n = |a: &mut Attachment<Loopback>, key: &[u8]| {
            pump_keys(a, &[b"\x00", key]);
            a.tree().selected_agent()
        };
        assert_eq!(n(&mut a, b"n"), Some(fails), "the oldest first, though it is no question");
        // Looked at, so it has left the inbox: the next `n` is the oldest left.
        assert_eq!(a.roster.inbox(), vec![stalls, asks]);
        assert_eq!(n(&mut a, b"n"), Some(stalls));
        assert_eq!(n(&mut a, b"n"), Some(asks));
        assert_eq!(a.roster.inbox(), vec![asks], "a question stays until it is answered");
        assert_eq!(n(&mut a, b"N"), Some(stalls), "N goes back, even to what has left");
        assert_eq!(n(&mut a, b"N"), Some(fails));
    }

    /// The next thing in the inbox may be in another project, and `n` goes
    /// there: it attaches to that project and lands on the agent once the
    /// project's layout has arrived.
    #[test]
    fn n_attaches_to_the_project_the_next_inbox_item_is_in_and_lands_on_it() {
        let elsewhere = SessionId::from_parts(2, 1);
        let run = RunId::from_parts(9, 1);
        let (mut a, mut peer, _g) = plain_shell();
        a.set_spaces(&[
            SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary {
                id: elsewhere,
                name: "other".to_owned(),
                ..snapshot(Vec::new()).summary
            },
        ]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(5)))).expect("say");
        peer.say(&DaemonMsg::AgentList(vec![artm_proto::AgentSummary {
            session: elsewhere,
            pane: pane_id(5),
            run,
            label: None,
            harness: None,
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]))
        .expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(
            a.tree().cursor(),
            Some(crate::tree::Node::Terminal(pane_id(0))),
            "nothing moved by itself"
        );
        let _ = peer.received();

        a.action("agent.focus_next_awaiting", 1).expect("n must not fail");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::Attach { session: Some(s), .. } if *s == elsewhere
            )),
            "n attaches to the project the agent is in: {sent:?}"
        );

        let mut snap = snapshot(vec![pane(4, None), pane(5, Some(run))]);
        snap.summary.id = elsewhere;
        snap.summary.name = "other".to_owned();
        snap.focus = pane_id(4);
        peer.say(&DaemonMsg::Attached { session: Box::new(snap), epoch: 2 }).expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(run), "the cursor lands on the agent");
        assert_eq!(a.workbench().view_pane(), Some(pane_id(5)), "and the view mirrors it");
        assert_eq!(a.workbench().focus(), PaneRole::View);
    }

    /// Walking the cursor onto an agent of another project switches to that
    /// project, and the focus stays in the sidebar so the walk can go on.
    #[test]
    fn the_cursor_walking_onto_another_projects_agent_attaches_there() {
        let elsewhere = SessionId::from_parts(2, 1);
        let run = RunId::from_parts(9, 1);
        let (mut a, mut peer, _g) = plain_shell();
        a.set_spaces(&[
            SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary {
                id: elsewhere,
                name: "other".to_owned(),
                ..snapshot(Vec::new()).summary
            },
        ]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(5)))).expect("say");
        peer.say(&DaemonMsg::AgentList(vec![artm_proto::AgentSummary {
            session: elsewhere,
            pane: pane_id(5),
            run,
            label: None,
            harness: None,
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]))
        .expect("say");
        pump_keys(&mut a, &[]);
        let _ = peer.received();
        a.bench.focus_role(PaneRole::Tree);

        // The waiting project sorts first, so its agent is the top stop; a
        // project row is never one.
        a.tree.select(crate::tree::Node::Terminal(pane_id(0)));
        a.move_cursor(-99);
        assert_eq!(a.tree().selected_agent(), Some(run), "the header was skipped");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::Attach { session: Some(s), .. } if *s == elsewhere
            )),
            "standing on it attaches to its project: {sent:?}"
        );

        let mut snap = snapshot(vec![pane(4, None), pane(5, Some(run))]);
        snap.summary.id = elsewhere;
        snap.summary.name = "other".to_owned();
        snap.focus = pane_id(4);
        peer.say(&DaemonMsg::Attached { session: Box::new(snap), epoch: 2 }).expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.tree().selected_agent(), Some(run), "the cursor stays on the agent");
        assert_eq!(a.workbench().view_pane(), Some(pane_id(5)), "and the view mirrors it");
        assert_eq!(a.workbench().focus(), PaneRole::Tree, "the focus stays in the sidebar");
    }

    /// Looking is what takes a finish out of the inbox, so a view on a
    /// terminal that has lost the focus is not looking.
    #[test]
    fn a_finish_on_screen_in_an_unfocused_terminal_stays_in_the_inbox() {
        let run = RunId::from_parts(7, 1);
        let g = grid_with("$ ", Size::new(48, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        a.tree.select_agent(run);
        a.follow_selection();
        // Focus out, then the agent fails while it is on screen.
        pump_keys(&mut a, &[b"\x1b[O"]);
        peer.say(&DaemonMsg::Events(vec![
            started_at(1, run, pane_id(1)),
            state_at(2, 100, run, TaskState::Failed),
        ]))
        .expect("say");
        pump_keys(&mut a, &[]);
        assert_eq!(a.roster.inbox(), vec![run], "nobody was looking");
        pump_keys(&mut a, &[b"\x1b[I"]);
        assert!(a.roster.inbox().is_empty(), "and once somebody is, it has been seen");
    }

    /// Moving the cursor across projects is free; going there is a key you
    /// press on purpose, because attaching re-sends a size the daemon applies
    /// to the whole session.
    #[test]
    fn selecting_an_agent_in_another_project_asks_to_attach_rather_than_reattaching() {
        let (mut a, mut peer, _g) = plain_shell();
        a.set_spaces(&[
            SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary {
                id: SessionId::from_parts(2, 1),
                name: "other".to_owned(),
                ..snapshot(Vec::new()).summary
            },
        ]);
        let _ = peer.received();

        a.tree.select(crate::tree::Node::Project(SessionId::from_parts(2, 1)));
        a.follow_selection();
        assert_eq!(
            a.workbench().view_pane(),
            None,
            "a project in another session has no pane this client can mirror"
        );
        assert!(peer.received().expect("decode").is_empty(), "and moving there sent nothing");

        a.action("session.attach_selected", 1).expect("the action must not fail");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::Attach { session: Some(s), .. } if *s == SessionId::from_parts(2, 1)
            )),
            "<CR> is what commits: {sent:?}"
        );
    }

    /// `g` with one harness skips the picker and asks what the agent is for;
    /// the line becomes the task, and nothing about where the user is looking
    /// moves: not the sidebar's cursor, not the focus, not the view.
    #[test]
    fn spawning_an_agent_asks_for_a_task_and_starts_it_in_the_background() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = vec!["claude".to_owned()];
        let _ = peer.received();
        let (cursor, focus, view) = (a.tree.cursor(), a.bench.focus(), a.mirror.focus());

        a.action("agent.spawn", 1).expect("the action must not fail");
        assert_eq!(a.picker_rows(), None, "one harness, nothing to pick");
        assert_eq!(a.prompt_text().as_deref(), Some(""), "the task line is up");
        assert!(peer.received().expect("decode").is_empty(), "nothing is sent yet");

        press(&mut a, b"fix the flaky parser test\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::SpawnWith { harness, task, label: None, branch: None, options, .. }
                    if harness == "claude"
                        && task.as_deref() == Some("fix the flaky parser test")
                        && options.is_empty()
            )),
            "{sent:?}"
        );
        assert!(
            !sent.iter().any(|m| matches!(
                m,
                ClientMsg::Input { .. } | ClientMsg::Attach { .. } | ClientMsg::SetLayout { .. }
            )),
            "never typed into a pane, and nothing moves: {sent:?}"
        );
        assert_eq!(a.note_text(), "started fix the flaky parser test (background)");
        assert_eq!((a.tree.cursor(), a.bench.focus(), a.mirror.focus()), (cursor, focus, view));
    }

    /// An empty task line starts the harness with no task.
    #[test]
    fn an_empty_task_line_starts_the_agent_with_no_task() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = vec!["claude".to_owned()];
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(
                |m| matches!(m, ClientMsg::SpawnWith { harness, task: None, .. } if harness == "claude")
            ),
            "{sent:?}"
        );
        assert_eq!(a.note_text(), "started claude (background)");
    }

    /// With several harnesses `g` is a picker first. A harness that cannot
    /// take a task says so in its row, and taking it starts it at once rather
    /// than asking for a task it would be refused.
    #[test]
    fn several_harnesses_are_a_picker_that_marks_the_one_without_a_task() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = vec!["claude".to_owned(), "aider".to_owned(), "codex".to_owned()];
        a.taskless = vec!["aider".to_owned()];
        let _ = peer.received();

        a.action("agent.spawn", 1).expect("the action must not fail");
        assert_eq!(
            a.picker_rows(),
            Some(vec![
                "claude".to_owned(),
                "aider · can't take a task".to_owned(),
                "codex".to_owned()
            ])
        );
        press(&mut a, b"j\r");
        assert_eq!(a.prompt_text(), None, "no task line for a harness that cannot take one");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(
                |m| matches!(m, ClientMsg::SpawnWith { harness, task: None, .. } if harness == "aider")
            ),
            "{sent:?}"
        );
        assert!(!sent.iter().any(|m| matches!(m, ClientMsg::Input { .. })), "{sent:?}");
    }

    /// The picker opens on the harness picked last, so starting a second
    /// agent of the same kind is `g`, `<CR>`, the task.
    #[test]
    fn the_picker_remembers_the_last_harness() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = vec!["claude".to_owned(), "codex".to_owned()];
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"j\r");
        assert!(a.prompt_text().is_some(), "codex takes a task");
        press(&mut a, b"one\r");
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r");
        press(&mut a, b"two\r");
        let sent = peer.received().expect("decode");
        let tasks: Vec<(&str, &str)> = sent
            .iter()
            .filter_map(|m| match m {
                ClientMsg::SpawnWith { harness, task: Some(task), .. } => {
                    Some((harness.as_str(), task.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(tasks, vec![("codex", "one"), ("codex", "two")]);
    }

    /// `<Esc>` on the picker sends nothing; neither does `<Esc>` on the task
    /// line.
    #[test]
    fn escape_at_either_step_starts_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = vec!["claude".to_owned(), "codex".to_owned()];
        a.decoder_timeout = Duration::ZERO;
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\x1b");
        assert_eq!(a.picker_rows(), None);
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r");
        press(&mut a, b"half a thought");
        press(&mut a, b"\x1b");
        assert_eq!(a.prompt_text(), None);
        assert_eq!(peer.received().expect("decode"), Vec::new(), "nothing of any kind");
    }

    /// `claude` with a defaulted `model` and an `effort` with choices and no
    /// default, plus a `deep` preset of it, as this client would have read
    /// them from its configuration.
    fn with_options(a: &mut Attachment<Loopback>) {
        a.harnesses = vec!["claude".to_owned(), "codex".to_owned()];
        let strings = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        a.spawn_options.insert(
            "claude".to_owned(),
            vec![
                SpawnOption {
                    name: "effort".to_owned(),
                    choices: strings(&["low", "high"]),
                    default: None,
                },
                SpawnOption {
                    name: "model".to_owned(),
                    choices: strings(&["opus", "sonnet", "haiku"]),
                    default: Some("opus".to_owned()),
                },
            ],
        );
        a.presets = vec![artm_config::PresetSpec {
            name: "claude-deep".to_owned(),
            harness: "claude".to_owned(),
            options: [("effort".to_owned(), "high".to_owned())].into(),
        }];
    }

    /// What one `SpawnWith` said: the harness, the task, the values.
    type Spawned = (String, Option<String>, Vec<(String, String)>);

    fn spawned(peer: &mut Peer) -> Vec<Spawned> {
        peer.received()
            .expect("decode")
            .into_iter()
            .filter_map(|m| match m {
                ClientMsg::SpawnWith { harness, task, options, .. } => {
                    Some((harness, task, options))
                }
                _ => None,
            })
            .collect()
    }

    fn pair(k: &str, v: &str) -> (String, String) {
        (k.to_owned(), v.to_owned())
    }

    /// Every row says what it would start with, a preset's values over its
    /// harness's defaults, and a preset is listed after the harnesses.
    #[test]
    fn the_picker_rows_show_their_option_values() {
        let (mut a, mut peer, _g) = plain_shell();
        with_options(&mut a);
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        assert_eq!(
            a.picker_rows(),
            Some(vec![
                "claude       opus".to_owned(),
                "codex".to_owned(),
                "claude-deep  high \u{b7} opus".to_owned(),
            ])
        );
    }

    /// `<CR>` on a row is the fast path: the task line, then the row's values
    /// as they stand -- the harness's defaults, sent explicitly.
    #[test]
    fn enter_on_a_row_sends_its_defaults() {
        let (mut a, mut peer, _g) = plain_shell();
        with_options(&mut a);
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r");
        assert_eq!(a.prompt_text().as_deref(), Some(""));
        press(&mut a, b"fix it\r");
        assert_eq!(
            spawned(&mut peer),
            vec![("claude".to_owned(), Some("fix it".to_owned()), vec![pair("model", "opus")])]
        );
    }

    /// A preset's row resolves to its harness and values; the daemon is never
    /// sent the preset's name. And it is what the picker opens on next.
    #[test]
    fn a_preset_row_resolves_to_its_harness_and_values() {
        let (mut a, mut peer, _g) = plain_shell();
        with_options(&mut a);
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"jj\r");
        press(&mut a, b"think hard\r");
        assert_eq!(
            spawned(&mut peer),
            vec![(
                "claude".to_owned(),
                Some("think hard".to_owned()),
                vec![pair("effort", "high"), pair("model", "opus")]
            )]
        );
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r\r");
        let again = spawned(&mut peer);
        assert_eq!(again.len(), 1, "{again:?}");
        assert_eq!(again[0].2, vec![pair("effort", "high"), pair("model", "opus")], "remembered");
    }

    /// `<Tab>` opens a form prefilled with the row's values; a value changed
    /// there is what is sent, after the task line.
    #[test]
    fn tab_opens_a_form_and_a_changed_value_is_sent() {
        let (mut a, mut peer, _g) = plain_shell();
        with_options(&mut a);
        a.decoder_timeout = Duration::ZERO;
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\t");
        assert!(matches!(a.overlay(), Some(Overlay::Form { .. })), "{:?}", a.overlay());
        assert!(peer.received().expect("decode").is_empty(), "nothing is sent yet");
        // effort: unset -> low; then model: opus -> sonnet.
        press(&mut a, b"\x1b[C");
        press(&mut a, b"\x1b[B");
        press(&mut a, b"\x1b[C");
        press(&mut a, b"\r");
        assert_eq!(a.prompt_text().as_deref(), Some(""), "then the task line");
        press(&mut a, b"go\r");
        assert_eq!(
            spawned(&mut peer),
            vec![(
                "claude".to_owned(),
                Some("go".to_owned()),
                vec![pair("effort", "low"), pair("model", "sonnet")]
            )]
        );
    }

    /// `<Esc>` in the form abandons the spawn whole.
    #[test]
    fn escape_in_the_form_sends_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        with_options(&mut a);
        a.decoder_timeout = Duration::ZERO;
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\t");
        press(&mut a, b"\x1b[C");
        press(&mut a, b"\x1b");
        assert!(a.overlay().is_none(), "{:?}", a.overlay());
        assert_eq!(peer.received().expect("decode"), Vec::new(), "nothing of any kind");
    }

    /// Against a daemon without `SPAWN_OPTIONS`, a row whose values are the
    /// harness's defaults goes on the older message -- that daemon applies
    /// the defaults itself -- and a preset's values are refused in a note
    /// rather than dropped.
    #[test]
    fn an_older_daemon_gets_the_defaults_and_is_refused_anything_else() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("the offer must go out");
        let hello = peer.expect_one().expect("a Hello must arrive");
        peer.answer_hello(
            &hello,
            Features::daemon_default() - Features::SPAWN_OPTIONS,
            true,
            false,
        )
        .expect("the peer must answer");
        client.settle().expect("the handshake must settle");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 1,
        })
        .expect("the peer must say Attached");
        let cfg = config();
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());
        a.attach(None, false).expect("attach must succeed");
        with_options(&mut a);
        let _ = peer.received();

        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"\r");
        press(&mut a, b"fix it\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::SpawnHarnessTask { harness, task, .. }
                    if harness == "claude" && task == "fix it"
            )),
            "{sent:?}"
        );

        a.action("agent.spawn", 1).expect("the action must not fail");
        press(&mut a, b"jj\r");
        press(&mut a, b"think\r");
        let sent = peer.received().expect("decode");
        assert!(
            !sent.iter().any(|m| matches!(
                m,
                ClientMsg::SpawnHarness { .. }
                    | ClientMsg::SpawnHarnessTask { .. }
                    | ClientMsg::SpawnWith { .. }
            )),
            "{sent:?}"
        );
        assert!(a.note_text().contains("chosen options"), "{}", a.note_text());
    }

    /// With no harness configured there is nothing to pick, and the note says
    /// where they come from.
    #[test]
    fn no_harness_is_a_note_rather_than_an_empty_picker() {
        let (mut a, mut peer, _g) = plain_shell();
        a.harnesses = Vec::new();
        let _ = peer.received();
        a.action("agent.spawn", 1).expect("the action must not fail");
        assert_eq!(a.picker_rows(), None);
        assert!(a.note_text().contains("[[harness]]"), "{}", a.note_text());
        assert!(peer.received().expect("decode").is_empty());
    }

    /// The case that used to be refused, asserted as the thing it now does.
    ///
    /// A waiting agent's keystroke went nowhere when the daemon drove the turn
    /// loop: that pane had no pty, and the client said so rather than sending
    /// one key at a time into nothing. Now every agent is a process in a pty,
    /// and the answer goes to it.
    #[test]
    fn typing_at_a_waiting_agent_answers_it() {
        let run = artm_core::RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(1)))).expect("say");
        peer.say(&DaemonMsg::AgentList(vec![artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane: pane_id(1),
            run,
            label: None,
            harness: Some("artm-agent".to_owned()),
            state: TaskState::AwaitingInput,
            confidence: Confidence::Certain,
            exit_code: None,
            worktree: None,
        }]))
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[b"y"]);

        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { pane, bytes }
                if *pane == pane_id(1) && bytes == b"y")),
            "the answer must reach the agent's own terminal: {sent:?}"
        );
    }

    /// The sidebar's lines are artm's own text, so they take no typing — and
    /// the refusal names the pane rather than leaving a dead keystroke.
    #[test]
    fn the_sidebar_panes_take_no_typing_and_say_so() {
        let (mut a, _p, _g) = plain_shell();
        a.bench.focus_role(PaneRole::Tree);
        a.forward_to_pane(b"x".to_vec()).expect("a refusal is not an error");
        assert!(a.note_text().contains("agents"), "the pane must be named: {}", a.note_text());
        assert!(a.note_text().contains("no typing"), "{}", a.note_text());
    }

    #[test]
    fn the_status_row_carries_the_mode_the_session_and_what_is_waiting() {
        let (a, _p, _g) = plain_shell();
        let line = a.status_line();
        assert!(line.starts_with("INSERT"), "{line}");
        assert!(line.trim_end().ends_with("work"), "the session, at the right edge: {line}");
        // Nothing is running, so nothing is counted: `0 waiting · 0 working`
        // was two numbers nobody acts on, on every row of every quiet session.
        assert!(!line.contains("waiting"), "a zero is not news: {line}");
        assert!(!line.contains(TaskState::Working.glyph()), "{line}");
    }

    /// **Waiting is a chip in the attention colour**, there only while
    /// something is: the colour the product reserves for "artm needs you" is
    /// spent on the status row exactly when artm does.
    #[test]
    fn a_waiting_agent_is_an_amber_chip_on_the_status_row() {
        let run = artm_core::RunId::from_parts(5, 1);
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(0),
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: artm_core::Confidence::Certain,
                    reason: artm_proto::Reason::HarnessReported { detail: None },
                    duration_in_prev_ms: 1,
                    urgency: artm_core::Urgency::High,
                }),
            },
        ]))
        .expect("say");
        let (_exit, _b) = drive(&mut a, &[]);
        let row = a.status_row();
        let words = format!(" {} 1 waiting ", TaskState::AwaitingInput.glyph());
        let chip = row.spans().iter().find(|s| s.text == words).expect("the chip");
        assert!(chip.attrs.contains(artm_grid::Attrs::REVERSE), "filled: {chip:?}");
        let amber = crate::status::RowStatus::Awaiting.colour(a.appearance).expect("a colour");
        assert_eq!(chip.fg, artm_grid::Color::indexed(amber), "in the attention colour");

        // On a light terminal the amber is colour 3, and a bold 3 is drawn as
        // bright 11 by every terminal that brightens bold: a pale field behind
        // the white text reverse video gives it. So no bold there.
        a.appearance = artm_term::Appearance::Light;
        let row = a.status_row();
        let chip = row.spans().iter().find(|s| s.text == words).expect("the chip");
        assert!(chip.attrs.contains(artm_grid::Attrs::REVERSE), "still filled: {chip:?}");
        assert!(!chip.attrs.contains(artm_grid::Attrs::BOLD), "and not brightened: {chip:?}");
    }

    /// **The pointer to the keyboard the product never had.** `help.rs` reads
    /// the live keymap and builds the panel; nothing told the user it was
    /// there. It is onboarding, so it goes away once the panel has been opened.
    #[test]
    fn the_row_names_the_key_that_opens_the_keys_until_it_has_been_used() {
        let (mut a, _p, _g) = plain_shell();
        let chord = a
            .router
            .keymap()
            .chord_for(Mode::Normal, "view.which_key")
            .expect("the default keymap binds the panel")
            .to_string();
        assert!(a.status_line().contains(&chord), "the resolved chord: {}", a.status_line());
        assert!(a.status_line().contains("keys"), "and what it is for: {}", a.status_line());

        // In normal mode the prefix is not part of it.
        a.router.set_mode(Mode::Normal);
        assert!(a.status_line().contains("? keys"), "{}", a.status_line());
        assert!(!a.status_line().contains(&chord), "the bare key: {}", a.status_line());
        a.router.set_mode(Mode::Insert);

        a.action("view.which_key", 1).expect("open it");
        assert!(
            !a.status_line().contains("keys"),
            "and then it stops taking the width: {}",
            a.status_line()
        );
    }

    /// A refusal is not the end of an attachment.
    #[test]
    fn a_daemon_refusal_is_reported_and_the_session_survives_it() {
        let (mut a, mut peer, _g) = plain_shell();
        peer.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::Refused,
            text: "that worktree is dirty".into(),
        })
        .expect("say");
        let (exit, _b) = drive(&mut a, &[]);
        assert_eq!(
            exit,
            Exit::Detached,
            "the refusal must not be what ended the attachment: the empty script is"
        );
        assert!(
            a.note_text().to_owned().contains("that worktree is dirty"),
            "{}",
            a.note_text().to_owned()
        );
        assert!(
            a.note_text().to_owned().contains("Refused"),
            "the code belongs there too for a script"
        );
    }

    /// A key bound to something this loop does not serve must say so.
    #[test]
    fn an_action_the_loop_does_not_serve_names_itself_rather_than_doing_nothing() {
        let (mut a, _peer, _g) = plain_shell();
        // `<C-Space> T` is `view.transcript`, which needs a
        // transcript view this client does not draw.
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"T"]);
        let line = a.note_text().to_owned();
        assert!(line.contains("cannot be shown here yet"), "it says so: {line}");
    }

    // ------------------------------------------------ restart and cancel

    /// `<C-Space> R` was in the default keymap with nothing behind it, so the
    /// client answered a key the product advertises by naming the action at the
    /// user. This is the wire reaching the daemon instead.
    #[test]
    fn leader_r_asks_the_daemon_to_restart_the_selected_run() {
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("$ ", Size::new(48, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(1)))).expect("say");
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"R"]);

        let controls: Vec<ClientMsg> = peer
            .received()
            .expect("decode")
            .into_iter()
            .filter(|m| matches!(m, ClientMsg::RunControl { .. }))
            .collect();
        assert_eq!(
            controls,
            vec![ClientMsg::RunControl { run, action: RunAction::Restart }],
            "one restart, for the run the cursor is on"
        );
        assert!(!a.status_line().contains("not wired"), "{}", a.status_line());
    }

    /// The compatibility rule, from the side that has to obey it. A daemon
    /// built before the restart rung existed cannot *skip* an unknown tag — it
    /// mis-decodes the rest of the stream — so the client must not send one.
    /// It must also not tear down the attachment over it: being older than its
    /// client is news, not a fault.
    #[test]
    fn a_daemon_that_never_heard_of_the_restart_rung_is_told_nothing_and_the_user_is() {
        let run = artm_core::RunId::from_parts(7, 1);
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(
            &hello,
            Features::daemon_default() & !artm_proto::Features::RUN_RESTART,
            true,
            false,
        )
        .expect("answer");
        client.settle().expect("settle");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None), pane(1, Some(run))])),
            epoch: 1,
        })
        .expect("attached");
        let cfg = config();
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());
        a.attach(None, false).expect("attach");
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(1)))).expect("say");

        let (exit, _b) = drive(&mut a, &[b"\x00", b"R"]);
        assert_eq!(exit, Exit::Detached, "the refusal must not end the attachment");
        let line = a.note_text().to_owned();
        assert!(line.contains("RUN_RESTART"), "the bit must be named: {line}");
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .all(|m| !matches!(m, ClientMsg::RunControl { .. })),
            "and not one byte of it went out"
        );
    }

    /// Bound, and deliberately answered with a sentence rather than a verb: a
    /// turn runs inside the agent's own process, so there is nothing between
    /// the daemon and it but a signal, and a signal is `run.interrupt`. If this
    /// ever becomes a `RunAction::Cancel`, this test is the record of what was
    /// argued first.
    #[test]
    fn leader_c_says_why_there_is_no_cancel_rather_than_inventing_one() {
        let (mut a, mut peer, _g) = plain_shell();
        let (_exit, _b) = drive(&mut a, &[b"\x00", b"c"]);
        let line = a.note_text();
        assert!(line.contains("no cancel rung"), "{line}");
        assert!(line.contains("run.interrupt"), "and where to go instead: {line}");
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .all(|m| !matches!(m, ClientMsg::RunControl { .. })),
            "and nothing was sent, because there is nothing to send"
        );
    }

    // ------------------------------------------------------------- the tabs

    fn pane_in(n: u32, window: u32) -> artm_proto::PaneSummary {
        artm_proto::PaneSummary { window: WindowId::from_parts(window, 1), ..pane(n, None) }
    }

    /// A snapshot of a session with two tabs, the second one active.
    fn two_tabs() -> SessionSnapshot {
        let mut snap = snapshot(vec![pane_in(0, 0), pane_in(1, 1)]);
        snap.summary.windows = 2;
        snap.active_window = WindowId::from_parts(1, 1);
        snap.focus = pane_id(1);
        snap
    }

    /// Every layout message this client sends.
    fn layout_ops(peer: &mut Peer) -> Vec<(WindowId, LayoutOp)> {
        peer.received()
            .expect("decode")
            .into_iter()
            .filter_map(|m| match m {
                ClientMsg::SetLayout { window, op } => Some((window, op)),
                _ => None,
            })
            .collect()
    }

    /// `t` is a request, not a local change: the window is the session's, so
    /// the daemon makes the tab and tells every attached client.
    #[test]
    fn t_asks_the_daemon_for_a_tab_in_the_window_the_client_is_in() {
        let (mut a, mut peer, _g) = plain_shell();
        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"t"]);
        assert_eq!(
            layout_ops(&mut peer),
            vec![(WindowId::from_parts(0, 1), LayoutOp::NewWindow)],
            "the active window from the snapshot is the one the op is addressed to"
        );
    }

    /// The client never names the tab it wants next: the daemon owns the order,
    /// and a client that did its own arithmetic would send a stale id the
    /// moment another client added a tab.
    #[test]
    fn g_t_cycles_through_the_daemon_and_a_count_rides_the_op() {
        let (mut a, mut peer, _g) = plain_shell();
        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"\t", b"\x1b[Z", b"3", b"\t"]);
        let window = WindowId::from_parts(0, 1);
        assert_eq!(
            layout_ops(&mut peer),
            vec![
                (window, LayoutOp::CycleWindow { delta: 1 }),
                (window, LayoutOp::CycleWindow { delta: -1 }),
                (window, LayoutOp::CycleWindow { delta: 3 }),
            ]
        );
    }

    /// The agreement that matters: the sidebar's cursor decides what the view
    /// shows and the daemon sizes only the active window's panes, so a tab
    /// change has to take the cursor with it — including a tab change another
    /// client made, which arrives as exactly the same `Attached`.
    #[test]
    fn a_window_change_moves_the_cursor_onto_the_new_windows_focused_pane() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane_in(0, 0)], &[(pane_id(0), &g)]);
        assert_eq!(a.workbench().view_pane(), Some(pane_id(0)));
        // Stepped rather than run to exit: the cursor has to be the *user's*
        // before the window changes, and an exhausted script is a detach.
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00", b"j"]);
        for _ in 0..2 {
            assert_eq!(a.step(&mut driver, &mut backend).expect("a pass must not fail"), None);
        }
        peer.say(&DaemonMsg::Attached { session: Box::new(two_tabs()), epoch: 2 })
            .expect("the peer must say Attached");
        let mut quiet = Scripted::empty();
        a.run(&mut quiet, &mut backend).expect("the loop must not fail");
        assert_eq!(
            a.workbench().view_pane(),
            Some(pane_id(1)),
            "the view must follow the active window, or the client and the daemon disagree \
             about what is on the screen"
        );
        assert_eq!(a.tree().cursor(), Some(crate::tree::Node::Terminal(pane_id(1))));
    }

    /// A tab you cannot see is a tab that does not exist.
    #[test]
    fn the_status_row_draws_every_tab_and_marks_the_active_one() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane_in(0, 0)], &[(pane_id(0), &g)]);
        assert!(
            !a.status_line().contains("tabs"),
            "one window is no tab list, as the sidebar draws no tab row for it: {}",
            a.status_line()
        );
        peer.say(&DaemonMsg::Attached { session: Box::new(two_tabs()), epoch: 2 })
            .expect("the peer must say Attached");
        let mut driver = Scripted::empty();
        let mut backend = NullBackend::new(SCREEN);
        a.run(&mut driver, &mut backend).expect("the loop must not fail");
        let line = a.status_line();
        assert!(line.contains("tabs 1 [2]"), "the second tab must be the marked one: {line}");
    }

    /// A daemon with no tabs is told nothing and the row says why, rather than
    /// the client sending a variant that peer cannot decode and reporting the
    /// decode failure as the tab key's effect.
    #[test]
    fn a_daemon_without_the_tabs_bit_is_sent_no_window_op_at_all() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("the offer must go out");
        let hello = peer.expect_one().expect("a Hello must arrive");
        peer.answer_hello(&hello, Features::daemon_default() - Features::TABS, true, false)
            .expect("the peer must answer");
        client.settle().expect("the handshake must settle");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 1,
        })
        .expect("the peer must say Attached");
        let cfg = config();
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());
        a.attach(None, false).expect("attach must succeed");

        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"t", b"\t"]);
        assert!(layout_ops(&mut peer).is_empty(), "an unnegotiated op must not go on the wire");
        assert!(
            a.note_text().to_owned().contains("does not serve tabs"),
            "{}",
            a.note_text().to_owned()
        );
    }

    /// Three unusable columns are worse than a sentence.
    #[test]
    fn a_terminal_too_narrow_for_three_columns_is_refused_with_its_own_size() {
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, Features::daemon_default(), true, false).expect("answer");
        client.settle().expect("settle");
        let cfg = config();
        let mut a = Attachment::new(client, &cfg, Size::new(40, 10), TermCaps::minimal());
        let err = a.attach(None, false).expect_err("a 40-column terminal cannot hold the layout");
        assert!(err.to_string().contains("40x10"), "{err}");
        assert!(
            peer.received().expect("decode").iter().all(|m| matches!(m, ClientMsg::Hello { .. })),
            "nothing may be attached to before the layout is known to fit"
        );
    }

    /// The loop must not present a frame when nothing changed.
    #[test]
    fn an_idle_tick_draws_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::empty();
        // The first pass draws; make the peer hang up two passes later so the
        // loop ends having ticked with nothing to say.
        peer.close();
        let _ = a.run(&mut driver, &mut backend).expect("run");
        let first = backend.frames;
        assert_eq!(first, 1, "exactly one frame for one change, got {first}");
    }

    #[test]
    fn the_cursor_is_placed_only_for_a_shell_whose_grid_is_authoritative() {
        let (mut a, _p, _g) = plain_shell();
        assert!(a.cursor().is_some(), "a primed shell pane owns the cursor");
        a.bench.focus_role(PaneRole::Tree);
        assert!(a.cursor().is_none(), "a locally composed pane has no daemon cursor to place");
    }

    /// A half-typed chord must not fire its prefix, and must not hang either.
    ///
    /// Driven with `keymap.timeout` at zero so the deadline is reached on the
    /// first idle wake: the behaviour under test is what happens *at* the
    /// deadline, and a test that slept for the real 500 ms would be measuring
    /// the clock rather than the code.
    /// Only bytes the decoder holds shorten the poll. A chord has no deadline,
    /// so sitting on the leader used to wake the loop every `keymap.timeout`
    /// for nothing.
    #[test]
    fn a_pending_chord_does_not_shorten_the_tick_but_a_held_byte_does() {
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.decoder_timeout = Duration::from_secs(5);
        press(&mut a, b"\x00");
        assert!(a.router.is_pending(), "the leader is waiting for its next key");
        assert!(!a.router.holds_bytes());
        a.decoder_timeout = Duration::from_millis(3);
        assert!(a.tick() > Duration::from_millis(3), "a chord is not on a clock: {:?}", a.tick());

        let mut fresh = attached(vec![pane(0, None)], &[(pane_id(0), &g)]).0;
        fresh.decoder_timeout = Duration::from_secs(5);
        press(&mut fresh, b"\x1b");
        assert!(fresh.router.holds_bytes(), "a lone Esc is held until its timeout");
        fresh.decoder_timeout = Duration::from_millis(3);
        assert!(fresh.tick() <= Duration::from_millis(3), "{:?}", fresh.tick());
    }

    /// `<Esc>` and a key pressed at typing pace are two keys, not `<M-key>`.
    ///
    /// Under the default `keymap.timeout` as loaded, not one set for the test:
    /// the default is the bug. At 600 ms the decoder still held the `<Esc>`
    /// when a `D` pressed a moment later arrived and read the pair as `<M-D>`,
    /// so closing a panel and pressing a command sent the wrong command. The
    /// 120 ms here is a quick typist's gap between two keys.
    #[test]
    fn a_lone_escape_is_released_inside_the_gap_between_two_typed_keys() {
        let (mut a, _p, _g) = plain_shell();
        press(&mut a, b"\x1b");
        assert!(a.router.holds_bytes(), "a lone Esc is held while it may start a sequence");
        std::thread::sleep(Duration::from_millis(120));
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert!(
            !a.router.holds_bytes(),
            "the Esc was still held after {:?}, so the next key would have become Alt+key",
            Duration::from_millis(120)
        );
    }

    /// `EINTR` and `EAGAIN` on the tty read are "nothing yet", not the end of
    /// input. Folded into `0`, a signal landing mid-read detached the user.
    #[test]
    fn an_interrupted_read_is_not_the_end_of_input() {
        #[derive(Debug)]
        struct Interrupted(u32);
        impl Driver for Interrupted {
            fn wait(&mut self, _t: Duration) -> Result<Wake> {
                Ok(Wake { input: true, wire: false, resized: false })
            }

            fn read_input(&mut self, _buf: &mut [u8]) -> Result<usize> {
                self.0 += 1;
                Err(Error::WouldBlock)
            }

            fn screen_size(&mut self) -> Option<Size> {
                Some(SCREEN)
            }
        }

        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let _ = peer.received();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Interrupted(0);
        for _ in 0..3 {
            assert!(a.step(&mut driver, &mut backend).expect("step").is_none(), "still attached");
        }
        assert!(driver.0 >= 3, "and it read each time it was woken");
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Detach)),
            "nothing told the daemon this client left"
        );
    }

    #[test]
    fn a_chord_nobody_finished_waits_until_escape_rather_than_a_deadline() {
        #[derive(Debug)]
        struct Quiet(std::collections::VecDeque<Vec<u8>>);
        impl Driver for Quiet {
            fn wait(&mut self, _t: Duration) -> Result<Wake> {
                // Idle once the script is done, which is what a real poll
                // returns when the user has stopped typing.
                Ok(Wake { input: !self.0.is_empty(), wire: false, resized: false })
            }

            fn read_input(&mut self, buf: &mut [u8]) -> Result<usize> {
                let Some(next) = self.0.pop_front() else { return Ok(0) };
                let n = next.len().min(buf.len());
                buf[..n].copy_from_slice(&next[..n]);
                Ok(n)
            }

            fn screen_size(&mut self) -> Option<Size> {
                Some(SCREEN)
            }
        }

        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.decoder_timeout = Duration::ZERO;
        let mut backend = NullBackend::new(SCREEN);
        // The one-shot prefix, pressed and then abandoned. It must not strand
        // the client in another mode or leave the chord armed.
        let mut driver = Quiet([b"\x00".to_vec()].into_iter().collect());
        for _ in 0..3 {
            assert!(a.step(&mut driver, &mut backend).expect("step").is_none());
        }
        // **It stays armed**, which is what this test now exists to prove. It
        // asserted the opposite until 2026-12-14: a chord was discarded once
        // `keymap.timeout` passed, so a leader pressed while reading the
        // which-key panel it had just raised was taken back underneath the
        // reader. Only `<Esc>` ends it now.
        assert!(a.router.is_pending(), "a chord waits for the user, not for a clock");
        assert_eq!(a.router.pending_chord(), "<C-Space>");
        assert_eq!(a.router.mode(), artm_config::Mode::Insert, "and the mode is untouched");

        let mut driver = Quiet([b"\x1b".to_vec()].into_iter().collect());
        for _ in 0..3 {
            assert!(a.step(&mut driver, &mut backend).expect("step").is_none());
        }
        assert!(!a.router.is_pending(), "`<Esc>` is what resolves it");
        assert!(
            a.note_text().to_owned().contains("cancelled"),
            "and it says the user changed their mind rather than that a key meant nothing: {}",
            a.note_text().to_owned()
        );
        assert_eq!(a.router.mode(), artm_config::Mode::Insert, "and typing resumes");
    }

    // ------------------------------------- `d` in the sidebar, and the endings

    /// A run in the roster, in whatever state, so a test can ask whether it is
    /// alive without replaying a transition into it.
    fn run_in_state(
        a: &mut Attachment<Loopback>,
        run: artm_core::RunId,
        pane: PaneId,
        state: TaskState,
    ) {
        a.roster.apply(&Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Started { run, pane, label: None, worktree: None }),
        });
        a.roster.apply(&Event {
            seq: 2,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::StateChanged {
                run,
                from: TaskState::Working,
                to: state,
                confidence: Confidence::Certain,
                reason: artm_proto::Reason::HarnessReported { detail: None },
                duration_in_prev_ms: 0,
                urgency: artm_core::Urgency::Low,
            }),
        });
        a.roster.attribute(SessionId::from_parts(1, 1), &[pane]);
    }

    fn in_sidebar(a: &mut Attachment<Loopback>, node: crate::tree::Node) {
        a.bench.focus_role(PaneRole::Tree);
        a.tree.select(node);
    }

    fn question(a: &Attachment<Loopback>) -> Option<String> {
        match a.overlay() {
            Some(Overlay::Confirm { confirm, .. }) => Some(confirm.question().to_owned()),
            _ => None,
        }
    }

    /// The trap this whole change exists to remove: `d` ended the session you
    /// were looking at in one keystroke, one letter from `<C-Space> D`'s
    /// dashboard. If this regresses, a slip of a finger detaches again.
    #[test]
    fn d_in_normal_mode_with_the_view_focused_no_longer_detaches_and_does_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        assert_eq!(a.workbench().focus(), PaneRole::View, "this test is about the view");

        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00", b"d"]);
        let exit = a.step(&mut driver, &mut backend).expect("step");
        let exit = exit.or(a.step(&mut driver, &mut backend).expect("step"));
        assert_eq!(exit, None, "`d` must not end the client");

        let sent = peer.received().expect("decode");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::Detach)),
            "and it must not have asked to detach either: {sent:?}"
        );
        assert!(
            a.note_text().contains('d'),
            "an unbound key says so rather than doing nothing silently: {:?}",
            a.note_text()
        );
    }

    /// `<C-d> <C-d>` is the closing sequence, and one `<C-d>` is not. The
    /// doubling is what makes it deliberate; a single one firing would be the
    /// old trap under a new key.
    #[test]
    fn c_d_twice_detaches_and_one_c_d_in_normal_mode_does_not() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();

        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00", b"\x04"]);
        let mut exit = None;
        for _ in 0..2 {
            exit = exit.or(a.step(&mut driver, &mut backend).expect("step"));
        }
        assert_eq!(exit, None, "one <C-d> must not detach");
        assert!(a.router.is_pending(), "it must be holding a chord open instead");
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Detach)),
            "and nothing was sent"
        );

        // The second one closes it.
        let (exit, _b) = drive(&mut a, &[b"\x04"]);
        assert_eq!(exit, Exit::Detached);
    }

    /// **The one that must not change.** `<C-d>` at a shell prompt is how a
    /// user ends their shell, and the passthrough list exists so artm never
    /// takes it. Binding a `<C-d>` *chord* in normal mode must not reach into
    /// insert mode, because that list is checked before the keymap and only
    /// there.
    #[test]
    fn c_d_in_insert_mode_still_reaches_the_pane_as_an_eof() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        assert_eq!(a.router.mode(), Mode::Insert, "insert is where a shell is typed at");

        // Stepped rather than driven to exit: an exhausted script is itself a
        // detach, so a loop run to the end would send one whatever the key did.
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x04"]);
        let exit = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(exit, None, "an EOF to the pane is not an ending for the client");

        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { bytes, .. } if bytes == b"\x04")),
            "the EOF must arrive at the pane's child, byte for byte: {sent:?}"
        );
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::Detach)),
            "and it must not have been read as the front of the detach chord"
        );
        assert!(!a.router.is_pending(), "nor have opened one");
    }

    /// `d` with the sidebar focused is live, and it is the same keystroke that
    /// does nothing in the view. The whole point of the `when` clause, through
    /// the real router rather than by calling the action.
    #[test]
    fn d_with_the_sidebar_focused_closes_what_the_cursor_is_on() {
        let run = artm_core::RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        run_in_state(&mut a, run, pane_id(1), TaskState::Finished);
        in_sidebar(&mut a, crate::tree::Node::Agent(run));
        let _ = peer.received();

        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00", b"d"]);
        for _ in 0..2 {
            assert_eq!(a.step(&mut driver, &mut backend).expect("step"), None);
        }
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::SetLayout { op: LayoutOp::Close { pane }, .. } if *pane == pane_id(1)
            )),
            "a finished agent's pane closes outright: {sent:?}"
        );
    }

    /// Each of the kinds the cursor can be on has exactly one ending, and `d`
    /// sends that one. A kind wired to the wrong message would close something
    /// the user was not looking at.
    #[test]
    fn d_sends_the_right_message_for_each_kind_of_row() {
        // A project: the session, and everything in it.
        let (mut a, mut peer, _g) = plain_shell();
        let session = SessionId::from_parts(1, 1);
        a.set_spaces(&[SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary }]);
        in_sidebar(&mut a, crate::tree::Node::Project(session));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        assert!(question(&a).is_some(), "a project with a live shell in it asks first");
        a.overlay_key(artm_config::Key::char('y')).expect("yes");
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::KillSession { session: s } if *s == session)),
            "a project is a session, and KillSession is what ends one"
        );

        // An agent: the run.
        let run = artm_core::RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        run_in_state(&mut a, run, pane_id(1), TaskState::Working);
        in_sidebar(&mut a, crate::tree::Node::Agent(run));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        a.overlay_key(artm_config::Key::char('y')).expect("yes");
        assert!(
            peer.received().expect("decode").iter().any(|m| matches!(
                m,
                ClientMsg::RunControl { run: r, action: RunAction::Kill } if *r == run
            )),
            "an agent is a run"
        );

        // A shell: the pane under the *cursor*, which need not be the one the
        // view is on.
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, None)], &[]);
        a.panes[1].exited = Some(0);
        in_sidebar(&mut a, crate::tree::Node::Terminal(pane_id(1)));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        assert_eq!(
            layout_ops(&mut peer),
            vec![(WindowId::from_parts(0, 1), LayoutOp::Close { pane: pane_id(1) })],
            "and it closes pane 1, not the pane the view happens to be showing"
        );
    }

    /// **A dead thing closes without a question.** A confirmation on a finished
    /// agent is the friction that teaches people to answer yes without reading,
    /// and then the one that mattered goes through too.
    #[test]
    fn a_dead_agent_and_an_exited_pane_close_with_no_question_at_all() {
        for state in [TaskState::Finished, TaskState::Failed, TaskState::Killed] {
            let run = artm_core::RunId::from_parts(7, 1);
            let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
            run_in_state(&mut a, run, pane_id(1), state);
            in_sidebar(&mut a, crate::tree::Node::Agent(run));
            let _ = peer.received();
            a.action("tree.close", 1).expect("the action must not fail");
            assert_eq!(question(&a), None, "{state:?} is over; there is nothing to confirm");
            assert_eq!(
                layout_ops(&mut peer),
                vec![(WindowId::from_parts(0, 1), LayoutOp::Close { pane: pane_id(1) })],
                "and its pane closed straight away: {state:?}"
            );
        }

        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, None)], &[]);
        a.panes[1].exited = Some(1);
        in_sidebar(&mut a, crate::tree::Node::Terminal(pane_id(1)));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        assert_eq!(question(&a), None, "a pane with an exit code has nothing left to kill");
        assert!(!layout_ops(&mut peer).is_empty(), "and it closed");
    }

    /// **An ended agent is closed, not killed.** `d` on a failed run used to
    /// send `RunAction::Kill`, which turned `✗ typecheck` and its `exit 2: tsc
    /// found 4 errors` into `⊘ typecheck` with no note, and left the row. Now
    /// its pane closes, the note says what it had been, and when the snapshot
    /// without the pane arrives the row is gone -- and stays gone when the
    /// daemon, which keeps the run's record, lists it again.
    #[test]
    fn d_on_a_failed_agent_closes_its_pane_and_row_and_never_kills_it() {
        let run = artm_core::RunId::from_parts(7, 1);
        let listed = artm_proto::AgentSummary {
            session: SessionId::from_parts(1, 1),
            pane: pane_id(1),
            run,
            label: Some("typecheck".to_owned()),
            harness: None,
            state: TaskState::Failed,
            confidence: Confidence::Certain,
            exit_code: Some(2),
            worktree: None,
        };
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        run_in_state(&mut a, run, pane_id(1), TaskState::Failed);
        a.roster.adopt_agents(std::slice::from_ref(&listed));
        in_sidebar(&mut a, crate::tree::Node::Agent(run));
        let _ = peer.received();

        a.action("tree.close", 1).expect("the action must not fail");
        assert_eq!(question(&a), None, "nothing is left to ask about");
        let sent = peer.received().expect("decode");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::RunControl { .. })),
            "an ended run has nothing to kill, and a kill would overwrite why it failed: {sent:?}"
        );
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::SetLayout { op: LayoutOp::Close { pane }, .. } if *pane == pane_id(1)
            )),
            "{sent:?}"
        );
        assert_eq!(a.note_text(), "closed typecheck (it had failed)");
        assert_eq!(a.roster.get(run).map(|e| e.state), Some(TaskState::Failed));

        // The daemon's answer: the session without that pane.
        let mut backend = NullBackend::new(SCREEN);
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 2,
        })
        .expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert!(a.roster.get(run).is_none(), "the row went with its pane");

        // And the listing that still names the run does not bring it back.
        peer.say(&DaemonMsg::AgentList(vec![listed])).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert!(a.roster.get(run).is_none(), "a closed run's record is not a row");
    }

    /// A live one asks, the question says what will be closed and what is in
    /// it, and **nothing is sent until the answer is yes**. If the send moved
    /// ahead of the answer, `<Esc>` would stop being an answer at all.
    #[test]
    fn a_live_agent_asks_a_question_that_names_it_and_sends_nothing_until_yes() {
        let run = artm_core::RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        run_in_state(&mut a, run, pane_id(1), TaskState::Working);
        in_sidebar(&mut a, crate::tree::Node::Agent(run));
        let _ = peer.received();

        a.action("tree.close", 1).expect("the action must not fail");
        let q = question(&a).expect("a working agent must be asked about");
        assert!(q.contains("kill agent"), "{q}");
        // `working`, not `Working`: one spelling for one closed set, the same
        // one `artm ls` and the pane header use. See `StateGlyph::describe`.
        assert!(q.contains("working"), "the question must say what state it is in: {q}");
        assert!(!q.contains("Working"), "and not in Rust's Debug spelling: {q}");
        assert!(
            peer.received().expect("decode").is_empty(),
            "and the kill must not have been sent yet"
        );
        assert!(a.router.is_capturing(), "the question has the keyboard while it is up");

        a.overlay_key(artm_config::Key::char('y')).expect("yes");
        assert!(a.overlay().is_none(), "answering takes the box down");
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::RunControl { action: RunAction::Kill, .. })),
            "and only now is it sent"
        );
    }

    /// `<Esc>` is no, `n` is no, and so is `<CR>` — because the default is no
    /// and `<CR>` is the key people hit to get a box off the screen. If `<CR>`
    /// ever became yes, every confirmation in this client would be a formality.
    #[test]
    fn escape_n_and_the_default_all_answer_no_and_send_nothing() {
        // `<CR>` is **not** in this list: it leaves the question up now, for
        // the reason `Confirm::key` gives -- it accepts in `Prompt`, and one
        // key must not mean the opposite in the box beside it.
        for key in [
            artm_config::Key::plain(artm_config::KeyCode::Esc),
            artm_config::Key::char('n'),
            artm_config::Key::ctrl('c'),
        ] {
            let run = artm_core::RunId::from_parts(7, 1);
            let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
            run_in_state(&mut a, run, pane_id(1), TaskState::AwaitingInput);
            in_sidebar(&mut a, crate::tree::Node::Agent(run));
            let _ = peer.received();

            a.action("tree.close", 1).expect("the action must not fail");
            assert!(question(&a).is_some(), "{key:?}: the question must be up first");
            a.overlay_key(key).expect("an answer");
            assert!(a.overlay().is_none(), "{key:?} must take the box down");
            assert!(
                peer.received().expect("decode").is_empty(),
                "{key:?} is no, and no sends nothing"
            );
            assert!(!a.router.is_capturing(), "{key:?}: and the keyboard comes back");
        }
    }

    /// A tab holding something alive asks, and a tab of exited panes does not —
    /// the same rule as everywhere else, applied to the fourth kind.
    #[test]
    fn d_on_a_tab_closes_the_window_and_asks_only_when_something_in_it_is_alive() {
        let (mut a, mut peer) = attached(vec![pane_in(0, 0), pane_in(1, 1)], &[]);
        peer.say(&DaemonMsg::Attached { session: Box::new(two_tabs()), epoch: 1 }).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::empty(), &mut backend).expect("step");
        in_sidebar(&mut a, crate::tree::Node::Tab(WindowId::from_parts(1, 1)));
        let _ = peer.received();

        a.action("tree.close", 1).expect("the action must not fail");
        let q = question(&a).expect("a tab with a live shell in it asks");
        assert!(q.contains("close tab 2"), "the question names the tab by position: {q}");
        assert!(q.contains("shell"), "and what is in it: {q}");
        assert!(peer.received().expect("decode").is_empty(), "nothing sent yet");
        a.overlay_key(artm_config::Key::char('y')).expect("yes");
        assert_eq!(
            layout_ops(&mut peer),
            vec![(WindowId::from_parts(1, 1), LayoutOp::CloseWindow)],
            "a tab is a window, and CloseWindow is what ends one"
        );

        // With everything in it exited, no question.
        a.panes[1].exited = Some(0);
        in_sidebar(&mut a, crate::tree::Node::Tab(WindowId::from_parts(1, 1)));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        assert_eq!(question(&a), None, "a tab of dead panes closes outright");
        assert_eq!(
            layout_ops(&mut peer),
            vec![(WindowId::from_parts(1, 1), LayoutOp::CloseWindow)]
        );
    }

    /// The daemon refuses a session's last window, so this is a **cannot** and
    /// not a confirm: a question whose yes cannot be honoured is a question
    /// that should not be asked. The rule gets a sentence instead.
    #[test]
    fn d_on_the_only_tab_says_why_rather_than_asking_a_question_it_cannot_honour() {
        let (mut a, mut peer, _g) = plain_shell();
        in_sidebar(&mut a, crate::tree::Node::Tab(WindowId::from_parts(0, 1)));
        let _ = peer.received();

        a.action("tree.close", 1).expect("the action must not fail");
        assert_eq!(question(&a), None, "there is nothing to ask about");
        assert!(a.note_text().contains("only tab"), "{}", a.note_text());
        assert!(
            a.note_text().contains('Q'),
            "and it names the key that does end a session: {}",
            a.note_text()
        );
        assert!(layout_ops(&mut peer).is_empty(), "and sent nothing");
    }

    /// `<CR>` on a tab commits to the tab. The active window is the session's,
    /// so this moves every attached client's screen — the documented trade,
    /// and the same one `<Tab>` already makes.
    #[test]
    fn enter_on_a_tab_row_makes_it_the_sessions_active_window() {
        let (mut a, mut peer) = attached(vec![pane_in(0, 0), pane_in(1, 1)], &[]);
        in_sidebar(&mut a, crate::tree::Node::Tab(WindowId::from_parts(1, 1)));
        let _ = peer.received();

        a.action("session.attach_selected", 1).expect("the action must not fail");
        assert_eq!(
            layout_ops(&mut peer),
            vec![(WindowId::from_parts(1, 1), LayoutOp::SelectWindow)],
            "and it must not have re-attached to the project it is under"
        );
    }

    // ------------------------------------------- copy mode, from the keyboard

    /// Tap keys one step at a time and leave the attachment live.
    ///
    /// Not [`drive`], which runs the loop to its exit: an exhausted script is a
    /// terminal that went away, so a `drive` is a whole attachment and copy
    /// mode's tests are sequences of keys with assertions between them.
    fn tap(a: &mut Attachment<Loopback>, backend: &mut NullBackend, keys: &[&[u8]]) {
        let mut driver = Scripted::new(keys);
        for _ in 0..keys.len() {
            a.step(&mut driver, backend).expect("step");
        }
    }

    /// Absorb whatever the peer has said, without pressing anything.
    fn pump(a: &mut Attachment<Loopback>, backend: &mut NullBackend) {
        let mut driver = Scripted::wire_only();
        a.step(&mut driver, backend).expect("step");
    }

    /// A cursor exists for exactly as long as a mode that reads history does.
    /// If this regresses, a block is left sitting in a live pane that no key
    /// moves — or copy mode has no cursor and every motion refuses.
    #[test]
    fn entering_copy_mode_puts_a_cursor_where_the_shell_left_one() {
        let g = shell_with_history();
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        assert!(a.copy_cursor().is_none(), "insert mode has no copy cursor");
        into_copy_mode(&mut a, &mut backend);
        let at = a.copy_cursor().expect("copy mode has a cursor");
        assert_eq!(
            at.line,
            i64::from(g.cursor().pos.row),
            "it starts where the eye already is, not at the top of the pane"
        );
    }

    /// The request this whole module exists for: select with the keyboard and
    /// copy what was selected. If it regresses, `v` highlights and `y` copies
    /// something else, or nothing.
    #[test]
    fn a_selection_extended_by_a_motion_is_what_y_copies() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);

        // To the start of the line the shell left the cursor on, then one word.
        tap(&mut a, &mut backend, &[b"0", b"v", b"e", b"y"]);
        assert_eq!(
            backend.clipboard,
            vec!["cargo".to_owned()],
            "v then e then y copies the word the cursor was on"
        );
    }

    /// `Y` is not a selection, which is the point of it: a key that yanks a
    /// line must work with nothing selected.
    #[test]
    fn yank_line_copies_the_cursors_whole_line_with_nothing_selected() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"Y"]);
        assert_eq!(backend.clipboard, vec!["cargo test -p artm".to_owned()]);
    }

    /// The invariant `Marked` exists for: a keyboard selection and a mouse
    /// selection can never both be live, so a press replaces one and `v`
    /// replaces the other. Two live selections would highlight one region and
    /// yank another.
    #[test]
    fn a_mouse_press_replaces_a_keyboard_selection_rather_than_joining_it() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"0", b"v", b"e"]);
        assert_eq!(a.marked_text().as_deref(), Some("cargo"));
        assert!(a.mouse_selection().is_none(), "the keyboard made this one");

        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("the layout fits");
        let click = sgr(0, rect.x + 6, rect.y, true);
        tap(&mut a, &mut backend, &[&click]);
        assert!(a.mouse_selection().is_some(), "the press is now the selection");
        assert_eq!(a.marked_text().as_deref(), Some(""), "and the keyboard's is gone");
    }

    /// Leaving copy mode with a selection up: the highlight goes, the cursor
    /// goes, and the view goes back to the live pane — because the next key
    /// types into it.
    #[test]
    fn leaving_copy_mode_with_a_selection_up_drops_all_of_it() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        // Standing in for the `Scroll` the window below answers.
        a.mirror.want_window(pane_id(0));

        let rows = i64::from(g.size().rows);
        let window = g.snapshot_window(
            artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols },
            g.size().rows,
        );
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        pump(&mut a, &mut backend);
        assert_eq!(a.scrolled_back(), Some(20), "a window is up");
        let _ = peer.received();

        // `k` rather than `j`: the window's last row is where the cursor was
        // pinned, so `j` is a request for rows this peer is not going to send.
        tap(&mut a, &mut backend, &[b"V", b"k"]);
        assert_eq!(a.router.mode(), Mode::VisualLine);
        let selected = a.marked_text().expect("two lines are selected");
        assert!(selected.contains('\n'), "a line-wise selection of two rows: {selected:?}");
        assert!(!a.highlight().is_empty(), "and they are highlighted");

        tap(&mut a, &mut backend, &[b"q"]);
        assert_eq!(a.router.mode(), Mode::Insert);
        assert!(a.marked_text().is_none(), "a selection nothing can extend is not a selection");
        assert!(a.copy_cursor().is_none(), "and the cursor goes with the mode");
        assert!(a.highlight().is_empty());
        assert_eq!(a.scrolled_back(), None, "the view is live before the next key types into it");
    }

    /// `<Esc>` from a visual mode is one step back, so the selection goes and
    /// the cursor stays: the user is still reading.
    #[test]
    fn escaping_a_visual_mode_drops_the_selection_and_keeps_the_cursor() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"0", b"v", b"l"]);
        assert_eq!(a.marked_text().as_deref(), Some("ca"), "the motion extended it");
        // Two, because a lone `<Esc>` waits for the decoder to rule out an
        // escape sequence; the second resolves the first.
        tap(&mut a, &mut backend, &[b"\x1b\x1b"]);
        assert_eq!(a.router.mode(), Mode::Copy);
        assert!(a.marked_text().is_none());
        assert!(a.copy_cursor().is_some(), "copy mode is still up, so its cursor is too");
    }

    /// `g g` is the one motion whose answer the client cannot compute: how far
    /// back there is to go is the daemon's, so the key asks.
    #[test]
    fn going_to_the_top_of_the_history_asks_the_daemon_how_far_that_is() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        let _ = peer.received();

        tap(&mut a, &mut backend, &[b"g", b"g"]);
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Top, .. })),
            "g g asks the daemon how far back there is to go: {sent:?}"
        );
    }

    /// The two halves joined: `/` opens the one line editor there is, the
    /// typing goes into it rather than to the pane, and `<CR>` hands the line
    /// to the matcher. If this regresses, copy mode has a key that opens a box
    /// nothing comes out of — or, worse, a `/` that types a slash into a shell.
    #[test]
    fn slash_opens_a_prompt_whose_line_moves_the_cursor_to_the_match() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"0"]);
        let from = a.copy_cursor().expect("copy mode has a cursor");

        tap(&mut a, &mut backend, &[b"/"]);
        assert!(a.overlay_has_keyboard(), "the prompt has the keyboard");
        assert_eq!(a.prompt_text().as_deref(), Some(""), "and it is empty");

        tap(&mut a, &mut backend, &[b"artm"]);
        assert_eq!(a.prompt_text().as_deref(), Some("artm"), "the typing went into the box");

        tap(&mut a, &mut backend, &[b"\r"]);
        assert!(!a.overlay_has_keyboard(), "<CR> closes it");
        let at = a.copy_cursor().expect("a cursor");
        assert_eq!(at.line, from.line, "the match is on this line");
        assert_eq!(at.col, 14, "and `artm` starts at column 14 of `cargo test -p artm`");
        assert_eq!(a.router.mode(), Mode::Copy, "searching does not leave copy mode");
    }

    /// `<Esc>` on the prompt abandons it, and abandoning means no search at
    /// all: not an empty pattern, not a scan, and nothing for `n` to repeat.
    #[test]
    fn escaping_the_search_prompt_searches_for_nothing() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"0"]);
        let from = a.copy_cursor().expect("a cursor");
        let _ = peer.received();

        // Two `<Esc>`s, because a lone one waits for the decoder to rule out an
        // escape sequence; the second resolves the first.
        tap(&mut a, &mut backend, &[b"?", b"artm", b"\x1b\x1b"]);
        assert!(!a.overlay_has_keyboard(), "<Esc> closes the prompt");
        assert!(a.prompt_text().is_none());
        assert_eq!(a.copy_cursor(), Some(from), "and the cursor did not move");
        assert!(
            rows_asked_for(&peer.received().unwrap_or_default()).is_empty(),
            "an abandoned prompt must not have asked for a window"
        );
        assert_eq!(
            a.last_pattern(),
            None,
            "an abandoned prompt leaves nothing for n to repeat, not even an empty pattern"
        );
    }

    /// A pattern that is not in the window on hand walks back a window at a
    /// time rather than asking for the history at once.
    #[test]
    fn a_search_for_something_outside_the_first_window_walks_back_through_history() {
        // A pane whose history holds the needle well above the viewport.
        let mut g = Grid::new(Size::new(60, 39), Limits::default());
        g.feed(b"the needle is here\r\n");
        for i in 0..200 {
            g.feed(format!("line {i}\r\n").as_bytes());
        }
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        let _ = peer.received();

        a.submit_search("needle", Toward::Older).expect("the search starts");
        let asked = rows_asked_for(&peer.received().expect("decode"));
        assert_eq!(asked.len(), 1, "one bounded request, not the whole transcript: {asked:?}");
        let mut next = asked[0];
        assert!(next < 0, "a window of history is above the viewport: {next}");

        // The daemon answers with that window, the scan asks for the next one,
        // and so on until the needle turns up.
        let mut windows = 1;
        loop {
            windows += 1;
            assert!(windows < copy::SEARCH_WINDOWS, "the scan must terminate");
            let rows = i64::from(g.size().rows);
            let window = g.snapshot_window(
                artm_core::Region { top: next, bot: next + rows, left: 0, right: g.size().cols },
                g.size().rows,
            );
            peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
            pump(&mut a, &mut backend);
            let more = rows_asked_for(&peer.received().expect("decode"));
            assert!(more.len() <= 1, "a scan asks for one window per answer: {more:?}");
            match more.first() {
                Some(top) => next = *top,
                None => break,
            }
        }
        assert!(windows > 2, "the needle was in the first window, so this proves nothing");
        assert!(
            a.note_text().to_owned().contains("needle"),
            "the match is reported on the status row: {}",
            a.note_text().to_owned()
        );
        let at = a.copy_cursor().expect("a cursor");
        assert!(at.line < 0, "the match is in the history, not on the live screen: {at:?}");
    }

    #[test]
    fn n_with_no_pattern_says_so_rather_than_doing_nothing() {
        let g = shell_with_history();
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        tap(&mut a, &mut backend, &[b"n"]);
        assert!(a.note_text().to_owned().contains("no pattern"), "{}", a.note_text().to_owned());
    }

    /// The two refusals, which are decisions rather than gaps: a client's rows
    /// carry no prompt mark and this client spawns nothing. If either silently
    /// started guessing, this is what would notice.
    #[test]
    fn the_prompt_and_open_bindings_refuse_by_name_rather_than_guessing() {
        let g = shell_with_history();
        let (mut a, _peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);

        tap(&mut a, &mut backend, &[b"g", b"p"]);
        let said = a.note_text();
        assert!(said.contains("OSC 133"), "it must name what is missing: {said}");
        assert!(said.contains("screen-scraping"), "and why it will not guess: {said}");

        tap(&mut a, &mut backend, &[b"g", b"o"]);
        let said = a.note_text().to_owned();
        assert!(said.contains("never spawns"), "{said}");
    }
    // ------------------------------------------- selecting with the mouse

    /// The request, end to end: drag over text in the shell pane, and let go.
    /// The text is on the clipboard and the cells it came from are in reverse
    /// video on the screen.
    #[test]
    fn dragging_in_the_shell_pane_highlights_the_text_and_copying_happens_on_release() {
        let g = grid_with("cargo test -p artm", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("the layout fits");

        // Press on the `c`, drag to the `o` of `cargo`, release there.
        let press = sgr(0, rect.x, rect.y, true);
        let drag = sgr(32, rect.x + 4, rect.y, true);
        let release = sgr(0, rect.x + 4, rect.y, false);
        let (_exit, backend) = drive(&mut a, &[&press, &drag, &release]);

        assert_eq!(
            backend.clipboard,
            vec!["cargo".to_owned()],
            "selecting something must put it on the clipboard"
        );
        let cell = a.painter().screen().get(rect.x, rect.y).expect("a cell in the shell pane");
        assert_eq!(cell.text.as_char(), Some('c'));
        assert!(
            cell.attrs.contains(artm_grid::Attrs::REVERSE),
            "an invisible selection is worse than none: {cell:?}"
        );
        assert!(
            !a.painter()
                .screen()
                .get(rect.x + 5, rect.y)
                .expect("a cell past the selection")
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "and the highlight must end where the drag did"
        );
    }

    /// The highlight is there *during* the drag, not only after it. A selection
    /// that only appears once the button comes up is a selection the user makes
    /// blind.
    #[test]
    fn the_highlight_is_on_the_screen_while_the_button_is_still_down() {
        let g = grid_with("selectable text", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let mut backend = NullBackend::new(SCREEN);
        let mut driver =
            Scripted::new(&[&sgr(0, rect.x, rect.y, true), &sgr(32, rect.x + 7, rect.y, true)]);
        for _ in 0..3 {
            a.step(&mut driver, &mut backend).expect("step");
        }
        assert_eq!(a.mouse_selection().map(Selection::phase), Some(Phase::Dragging));
        assert!(
            a.painter()
                .screen()
                .get(rect.x + 7, rect.y)
                .expect("a cell under the pointer")
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "the highlight must follow the pointer rather than wait for the release"
        );
        assert!(backend.clipboard.is_empty(), "and nothing is copied until the button comes up");
    }

    /// A plain click is a focus gesture. Emptying the clipboard over one would
    /// lose whatever the user copied a minute ago.
    #[test]
    fn a_click_that_selects_nothing_leaves_the_clipboard_alone_and_says_so() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let press = sgr(0, rect.x + 3, rect.y + 2, true);
        let release = sgr(0, rect.x + 3, rect.y + 2, false);
        let (_exit, backend) = drive(&mut a, &[&press, &release]);
        assert!(backend.clipboard.is_empty(), "an empty selection is not a copy of nothing");
        assert!(
            a.note_text().to_owned().contains("nothing selected"),
            "{}",
            a.note_text().to_owned()
        );
        assert_eq!(a.bench.focus(), PaneRole::View, "and the click still moved focus");
    }

    /// Click to focus must keep working: it was the one thing the mouse did
    /// before there was a selection, and a selection that broke it would be a
    /// regression in exchange for a feature.
    #[test]
    fn a_click_in_another_pane_still_focuses_it_and_ends_the_selection() {
        let g = grid_with("text", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let shell = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let roster = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        let in_shell = sgr(0, shell.x, shell.y, true);
        let drag = sgr(32, shell.x + 3, shell.y, true);
        let in_roster = sgr(0, roster.x + 1, roster.y + 1, true);
        let (_exit, _b) = drive(&mut a, &[&in_shell, &drag, &in_roster]);
        assert_eq!(a.bench.focus(), PaneRole::Tree);
        assert!(
            a.mouse_selection().is_none_or(Selection::is_empty),
            "clicking somewhere else is how a user clears a selection"
        );
    }

    /// A click into the sidebar leaves insert mode, as the focus keys do: the
    /// two input devices must agree about what mode a pane is in, or `j` after
    /// a click is refused as typing where `j` after `<C-Space> h` moves.
    #[test]
    fn clicking_into_the_sidebar_from_insert_mode_switches_to_normal() {
        let g = grid_with("text", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        a.bench.focus_role(PaneRole::View);
        a.router.set_mode(Mode::Insert);
        let roster = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        let click = sgr(0, roster.x + 1, roster.y + 1, true);
        let (_exit, _b) = drive(&mut a, &[&click]);
        assert_eq!(a.bench.focus(), PaneRole::Tree);
        assert_eq!(a.router.mode(), Mode::Normal, "so j and k are the sidebar's keys");
    }

    /// The scroll wheel is reported through the same mechanism as a click and
    /// used to decode as one. A user scrolling to look at something must not
    /// find their selection silently replaced by a one-cell one.
    #[test]
    fn scrolling_does_not_disturb_a_selection() {
        let g = grid_with("precious selection", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let press = sgr(0, rect.x, rect.y, true);
        let drag = sgr(32, rect.x + 7, rect.y, true);
        let release = sgr(0, rect.x + 7, rect.y, false);
        let wheel_up = sgr(64, rect.x + 2, rect.y + 2, true);
        let (_exit, backend) = drive(&mut a, &[&press, &drag, &release, &wheel_up]);
        assert_eq!(backend.clipboard, vec!["precious".to_owned()]);
        assert_eq!(
            a.mouse_selection().map(Selection::span),
            Some((Pos::new(0, 0), Pos::new(7, 0))),
            "a wheel notch is not a press and must not re-anchor anything"
        );
    }

    /// The scroll-underneath question, answered. A selection is anchored to
    /// screen cells rather than to lines of the transcript, so there is nothing
    /// to hold it still as the content moves; a highlight left in place would
    /// mark cells that no longer hold the text it was made of. The copy already
    /// on the clipboard stays.
    #[test]
    fn a_selection_is_dropped_when_the_panes_content_changes_under_it() {
        let mut g = grid_with("first line", Size::new(60, 39));
        let (mut a, mut peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let mut backend = NullBackend::new(SCREEN);
        // A wheel notch last, which this loop ignores: the script must still
        // have something in it, because an exhausted one reads zero bytes, that
        // is a detach, and a detached loop returns before it reads the wire.
        let mut driver = Scripted::new(&[
            &sgr(0, rect.x, rect.y, true),
            &sgr(32, rect.x + 4, rect.y, true),
            &sgr(0, rect.x + 4, rect.y, false),
            &sgr(64, rect.x, rect.y, true),
        ]);
        for _ in 0..3 {
            a.step(&mut driver, &mut backend).expect("step");
        }
        assert_eq!(backend.clipboard, vec!["first".to_owned()], "copied before anything moved");
        assert!(a.mouse_selection().is_some());

        // The shell says something, which is what a shell does.
        g.feed(b"\r\nsecond line");
        peer.say(&DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane_id(0), g.take_delta())],
            focus: pane_id(0),
        })
        .expect("say");
        a.step(&mut driver, &mut backend).expect("step");
        assert!(a.mouse_selection().is_none(), "the screen under the highlight moved");
        assert_eq!(
            backend.clipboard,
            vec!["first".to_owned()],
            "and what was already copied stays copied"
        );
    }

    /// `copy.yank` was in the keymap with nothing behind it. It copies what the
    /// mouse selected, and names the gap when there is nothing to copy rather
    /// than doing nothing.
    #[test]
    fn copy_yank_copies_the_mouse_selection_and_says_so_when_there_is_none() {
        let g = grid_with("yank me", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let mut backend = NullBackend::new(SCREEN);

        // Two taps of `<C-Space>` for normal mode — one tap is the one-shot
        // leader chord — then `[` into copy mode and `y`. `copy.yank` is bound
        // in copy mode and nowhere else, which is the keymap's own decision:
        // there was no leader binding for this to take.
        let mut driver = Scripted::new(&[b"\x00", b"\x00", b"[", b"y"]);
        for _ in 0..4 {
            a.step(&mut driver, &mut backend).expect("step");
        }
        assert!(backend.clipboard.is_empty());
        assert!(
            a.note_text().to_owned().contains("nothing selected"),
            "{}",
            a.note_text().to_owned()
        );

        let mut driver = Scripted::new(&[
            &sgr(0, rect.x, rect.y, true),
            &sgr(32, rect.x + 3, rect.y, true),
            &sgr(0, rect.x + 3, rect.y, false),
            b"y",
        ]);
        for _ in 0..4 {
            a.step(&mut driver, &mut backend).expect("step");
        }
        assert_eq!(
            backend.clipboard,
            vec!["yank".to_owned(), "yank".to_owned()],
            "once on release and once for the key, which is still in copy mode"
        );
    }

    /// Nothing comes back from an OSC 52, so the one thing artm must not do is
    /// claim the clipboard was set.
    #[test]
    fn what_the_status_row_says_about_a_copy_is_what_artm_sent_and_not_what_the_terminal_did() {
        let g = grid_with("hello", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let (_exit, _b) = drive(
            &mut a,
            &[
                &sgr(0, rect.x, rect.y, true),
                &sgr(32, rect.x + 4, rect.y, true),
                &sgr(0, rect.x + 4, rect.y, false),
            ],
        );
        let line = a.note_text().to_owned();
        assert!(line.contains("sent to the clipboard"), "{line}");
        assert!(line.contains("cannot confirm"), "{line}");
    }

    /// Under `passthrough` the mouse is the pane's and the terminal's, and
    /// artm must not grow a selection that steals it back.
    ///
    /// No longer the default — see
    /// `a_pane_that_wants_no_mouse_leaves_the_selection_to_artm` — so the mode
    /// is set explicitly here, which is also the point: it still works.
    ///
    /// What the pane receives is the report **in its own coordinates**, which
    /// is the one thing this used to get wrong: the bytes went out verbatim, in
    /// screen coordinates, so a child that handled the mouse saw every click
    /// offset by wherever the pane happened to start. See
    /// `select::in_pane_coordinates`.
    #[test]
    fn passthrough_makes_no_selection_and_sends_the_report_to_the_pane() {
        let g = grid_with("not mine", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        a.mouse = artm_config::schema::MouseMode::Passthrough;
        let _ = peer.received();
        let rect = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let press = sgr(0, rect.x, rect.y, true);
        let (_exit, backend) = drive(&mut a, &[&press]);
        assert!(a.mouse_selection().is_none(), "passthrough means artm does not act on the mouse");
        assert!(backend.clipboard.is_empty());
        let sent = peer.received().expect("decode");
        let in_frame = sgr(0, 0, 0, true);
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { bytes, .. } if *bytes == in_frame)),
            "the pane's own first cell, not the screen cell the pane starts at: {sent:#?}"
        );
    }

    /// A press in the sidebar is not the start of a selection in the view.
    ///
    /// It was, and invisibly: `view_pos` clamped every report into the view's
    /// rect, so pressing in the sidebar and dragging selected shell output the
    /// pointer had never been over. The clamping is right *during* a drag and
    /// wrong at the press, which is why there are now two functions.
    #[test]
    fn a_press_outside_the_view_starts_no_selection_in_it() {
        let g = grid_with("abcdefghij", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let sidebar = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        let view = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        assert_ne!(sidebar.x, view.x, "the fixture must actually have two panes");

        let press = sgr(0, sidebar.x, sidebar.y + 1, true);
        let drag = sgr(32, sidebar.x + 2, sidebar.y + 1, true);
        let release = sgr(0, sidebar.x + 2, sidebar.y + 1, false);
        let (_exit, backend) = drive(&mut a, &[&press, &drag, &release]);

        assert!(
            a.mouse_selection().is_none(),
            "a gesture that began outside the view must not select inside it"
        );
        assert!(
            backend.clipboard.is_empty(),
            "and nothing may be copied: the clipboard the user filled earlier survives"
        );
    }

    /// The gesture that does work, end to end: press in the view, drag, let
    /// go, and the text is on its way to the clipboard with no key pressed.
    #[test]
    fn a_drag_inside_the_view_copies_on_release() {
        let g = grid_with("abcdefghij", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let view = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let press = sgr(0, view.x, view.y, true);
        let drag = sgr(32, view.x + 3, view.y, true);
        let release = sgr(0, view.x + 3, view.y, false);
        let (_exit, backend) = drive(&mut a, &[&press, &drag, &release]);
        assert_eq!(
            backend.clipboard.last().map(String::as_str),
            Some("abcd"),
            "copy on select, with no key pressed: {:?}",
            backend.clipboard
        );
    }

    /// A drag that leaves the pane means "keep going to the edge", which is
    /// what every terminal does, and the highlight must not reach the pane
    /// beside it on the way.
    #[test]
    fn a_drag_out_of_the_pane_clamps_to_it_rather_than_selecting_the_pane_beside_it() {
        let g = grid_with("abcdefghij", Size::new(60, 39));
        let (mut a, _peer) = attached_for_the_mouse(&g);
        let view = a.bench.content_rect(SCREEN, PaneRole::View).expect("fits");
        let sidebar = a.bench.content_rect(SCREEN, PaneRole::Tree).expect("fits");
        // Press inside the view, then drag off its right-hand edge — the rule
        // column and then the screen's edge, neither of which is a cell the
        // grid has.
        let press = sgr(0, view.x, view.y, true);
        let drag = sgr(32, SCREEN.cols - 1, view.y, true);
        let (_exit, _b) = drive(&mut a, &[&press, &drag]);
        assert_eq!(
            a.mouse_selection().map(Selection::head),
            Some(Pos::new(view.w - 1, 0)),
            "the head stops at the last column the view's own content has"
        );
        assert!(
            !a.painter()
                .screen()
                .get(sidebar.x, sidebar.y)
                .expect("a cell in the sidebar")
                .attrs
                .contains(artm_grid::Attrs::REVERSE),
            "and the sidebar is not part of anybody's selection"
        );
    }

    // ------------------------------------------------ what another project says

    /// A session that turns up while attached arrives as an event, which
    /// carries no pane count — so the client asks for a listing, and the
    /// project's row says what is in it once the answer lands.
    #[test]
    fn a_project_learned_about_from_an_event_gets_its_shell_count_from_a_listing() {
        let (mut a, mut p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::wire_only();
        let _ = p.received().expect("drain the attach");

        p.say(&DaemonMsg::Events(vec![Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::SessionCreated {
                session: SessionId::from_parts(2, 1),
                name: "koki".to_owned(),
                workspace: WorkspaceId::from_parts(1, 1),
            },
        }]))
        .expect("the peer must say so");
        let _ = a.step(&mut driver, &mut backend).expect("step");

        assert!(
            p.received()
                .expect("the peer must read")
                .iter()
                .any(|m| matches!(m, ClientMsg::ListSessions)),
            "a project with no count asks for a listing"
        );

        let koki = SessionSummary {
            id: SessionId::from_parts(2, 1),
            name: "koki".to_owned(),
            workspace: WorkspaceId::from_parts(1, 1),
            worktree: None,
            panes: 3,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        };
        // The attached session is in the listing too, named as it was: a merge
        // adopts the listing's name, and renaming the project under the cursor
        // would be a different bug.
        let here = SessionSummary {
            id: SessionId::from_parts(1, 1),
            name: "work".to_owned(),
            panes: 1,
            ..koki.clone()
        };
        p.say(&DaemonMsg::SessionList(vec![here, koki])).expect("the peer answers");
        // One step to absorb the listing, one to paint the row it changed.
        let _ = a.step(&mut driver, &mut backend).expect("step");
        let _ = a.step(&mut driver, &mut backend).expect("step");

        let sidebar: Vec<String> = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        let row = sidebar.iter().find(|l| l.contains("koki")).unwrap_or_else(|| {
            panic!("the other project must be in the sidebar:\n{}", sidebar.join("\n"))
        });
        assert!(row.contains("▫3"), "and say how many shells are in it: {row:?}");
    }

    /// The cursor on an agent in another project is the moment you decide
    /// whether to go there. The view used to be titled `view` over one
    /// sentence; it is titled like any run, with the project named, and says
    /// what the roster knows: the note, the branch and the spend.
    #[test]
    fn an_agent_in_another_project_titles_the_view_and_says_what_is_known() {
        let g = grid_with("the shell is here", Size::new(48, 39));
        let (mut a, _p) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let infra = SessionId::from_parts(2, 1);
        a.set_spaces(&[
            SessionSummary { name: "webshop".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary { id: infra, name: "infra".to_owned(), ..snapshot(Vec::new()).summary },
        ]);
        let run = artm_core::RunId::from_parts(9, 1);
        let wt = artm_core::WorktreeId::from_parts(3, 1);
        a.roster.adopt_worktrees(&[artm_proto::WorktreeSummary {
            id: wt,
            path: "/src/wt/typecheck".to_owned(),
            repo: "/src/infra".to_owned(),
            branch: Some("artm/typecheck".to_owned()),
            created_by_artm: true,
            in_use_by: 1,
        }]);
        a.roster.adopt_agents(&[artm_proto::AgentSummary {
            session: infra,
            pane: artm_core::PaneId::from_parts(40, 1),
            run,
            label: Some("typecheck".to_owned()),
            harness: Some("claude".to_owned()),
            state: TaskState::Failed,
            confidence: Confidence::Certain,
            exit_code: Some(2),
            worktree: Some(wt),
        }]);
        a.roster.adopt_notes(&[artm_proto::AgentNote {
            run,
            state_since_ms: crate::cli::epoch_ms().saturating_sub(120_000),
            note: Some("3 type errors in billing.rs".to_owned()),
        }]);
        a.roster.adopt_tokens(&[artm_proto::RunTokens {
            run,
            tokens: artm_proto::TokenCount { input: 96_400, cached: 0, output: 7_250 },
        }]);
        a.tree.select_agent(run);
        a.follow_selection();
        a.needs_paint = true;
        let (_exit, _b) = drive(&mut a, &[]);

        assert_eq!(a.workbench().view_pane(), None, "its screen is not this client's");
        let title = a.view_title().expect("an agent elsewhere is titled");
        assert!(
            title.starts_with("✗ typecheck · infra · failed 2m"),
            "titled like a run here, with its project: {title:?}"
        );
        assert!(title.ends_with("· exit 2"), "{title:?}");

        let screen: Vec<String> = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        let screen = screen.join("\n");
        assert!(screen.contains("typecheck · infra · failed"), "on the frame: {screen}");
        assert!(screen.contains("switching to this agent's project"), "{screen}");
        assert!(screen.contains("3 type errors in billing.rs"), "the note: {screen}");
        assert!(screen.contains("artm/typecheck"), "the branch: {screen}");
        assert!(screen.contains("96k in 7.2k out"), "the spend: {screen}");
    }

    // ------------------------------------------------ modes with nothing in them

    /// `:` used to be a one-way door: command mode bound nothing, every key in
    /// it was swallowed, and the status row said `COMMAND` and no more. The
    /// keymap's `<Esc>` was the first half of the fix and the line editor is the
    /// second — the mode now has something in it — so what this asserts is that
    /// the two agree: entering it puts a prompt up, and leaving it takes the
    /// prompt and the mode together.
    #[test]
    fn command_mode_opens_a_prompt_and_escape_leaves_both_at_once() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        // Two taps for normal mode, then `:`.
        let mut driver = Scripted::new(&[b"\x00\x00:"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.router.mode(), artm_config::Mode::Command);
        assert!(a.overlay_has_keyboard(), "and the prompt has the keyboard");
        let status = a.status_line();
        assert!(status.contains("COMMAND"), "{status}");
        assert!(
            !status.contains("no line editor"),
            "the note that stood in for this is gone: {status}"
        );

        // Two, because a lone `<Esc>` waits for the decoder to rule out an
        // escape sequence; the second resolves the first.
        let mut driver = Scripted::new(&[b"\x1b\x1b"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.prompt_text().is_none(), "`<Esc>` took the prompt");
        assert_eq!(
            a.router.mode(),
            artm_config::Mode::Normal,
            "and the mode with it: `:` is a normal-mode key, so that is where it goes back to"
        );
    }

    /// The modes this client still has nothing behind keep saying so.
    #[test]
    fn a_mode_with_nothing_behind_it_still_names_the_key_that_undoes_it() {
        // Search is *served* now — a prompt reads the line and `copy::Scan`
        // looks through the rows — so what is left to say about the mode is
        // that it is not where search lives. A user keymap can still bind
        // `mode.search`, so the sentence has to keep naming the way out.
        let note = unserved_mode(Mode::Search).expect("search mode itself binds nothing");
        assert!(note.contains("/ and ?"), "the keys that do it are named: {note}");
        assert!(note.contains("<Esc> leaves"), "{note}");
        assert_eq!(unserved_mode(Mode::Command), None, "command mode is a prompt now");
        for mode in [Mode::Visual, Mode::VisualLine, Mode::VisualBlock] {
            assert_eq!(unserved_mode(mode), None, "{} selects for real now", mode.name());
        }
    }

    /// The modes that *are* served say nothing extra, so the row is not a
    /// standing complaint about normal mode.
    #[test]
    fn a_mode_that_is_served_adds_no_note() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.router.mode(), artm_config::Mode::Normal);
        let status = a.status_line();
        assert!(status.contains("NORMAL"), "{status}");
        assert!(!status.contains("<Esc> leaves"), "{status}");
    }

    // ------------------------------------------------ the which-key panel

    /// The binding `artm-config` has carried since the first commit, finally
    /// drawing something. `<C-Space>` is the one-shot prefix as well as the
    /// leader, so this is the chord a user types at a shell prompt without
    /// leaving insert mode.
    #[test]
    fn leader_question_mark_draws_the_keys_over_the_panes() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00?"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open(), "the panel is open");
        // A pass paints before it reads, so the frame carrying the panel is
        // the next one. The panel is state, not a one-off draw, which is
        // exactly what makes that harmless.
        let _ = a.step(&mut Scripted::empty(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("keys ·"), "the panel is on the screen: {screen}");
        // **In English.** The panel exists to teach the keyboard and it used
        // to read `agent focus next awaiting` -- a de-punctuated action name,
        // because all 160 built-in bindings were inserted with `desc: None`.
        assert!(
            screen.contains("pick an agent from a list"),
            "and it says what the keys do, in words: {screen}"
        );
        assert!(
            !screen.contains("agent focus next awaiting"),
            "and not as an action identifier: {screen}"
        );
        assert!(
            !a.status_line().contains("not drawn yet"),
            "the note that stood in for this is gone: {}",
            a.status_line()
        );
    }

    /// And from normal mode, where it is a plain two-key chord rather than a
    /// one-shot: `<C-Space>` is the leader *and* the mode switch, and the two
    /// readings must not fight.
    #[test]
    fn the_same_chord_works_from_normal_mode() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        // Two taps for the sticky mode, then the leader and the key.
        let mut driver = Scripted::new(&[b"\x00\x00\x00?"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.router.mode(), artm_config::Mode::Normal);
        assert!(a.help_is_open(), "the panel is open in normal mode too");
    }

    /// Dismissal, and the rule behind it: the key that closes the panel is
    /// also the key that does the next thing.
    #[test]
    fn the_next_keystroke_closes_the_panel_and_still_does_its_job() {
        let (mut a, mut p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00?"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open());
        let _ = p.received().expect("drain what attaching sent");

        let mut driver = Scripted::new(&[b"x"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(!a.help_is_open(), "typing closed it");
        assert!(
            p.received()
                .expect("the peer must read")
                .iter()
                .any(|m| matches!(m, ClientMsg::Input { .. })),
            "the keystroke that closed it still reached the pane"
        );
    }

    /// Pressing it again closes it, which is what anybody will try first.
    #[test]
    fn the_binding_is_a_toggle() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        for (n, expect) in [(1, true), (2, false), (3, true)] {
            let mut driver = Scripted::new(&[b"\x00?"]);
            let _ = a.step(&mut driver, &mut backend).expect("step");
            assert_eq!(a.help_is_open(), expect, "after {n} presses");
        }
    }

    /// Reading the panel and then choosing from it: the leader on its own
    /// leaves the menu up, because the chord it opens is the one the panel is
    /// explaining.
    #[test]
    fn a_half_typed_chord_leaves_the_panel_up() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00?"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open());

        let mut driver = Scripted::new(&[b"\x00"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open(), "the leader alone is not an answer, so the menu stays");
        assert!(a.router.in_oneshot(), "and the chord it opened is waiting for the next key");
    }

    // ------------------------------------------------ the event log and the dashboard

    /// `<C-Space> e`, which used to report its own name. The events are the
    /// ones the client folded on the way past, described by `dash`'s own
    /// function, so this asserts the whole path: a daemon message, the ring,
    /// the panel and the composed screen.
    #[test]
    fn leader_e_draws_the_events_this_client_kept() {
        let (mut a, mut p, _g) = plain_shell();
        let run = RunId::from_parts(7, 1);
        p.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(0)))).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        // One step does both: `step` absorbs the socket before it reads the
        // terminal. A step with an exhausted script in between would read zero
        // bytes, which is a terminal that went away, and the loop would detach
        // before the key was ever pressed.
        let mut driver = Scripted::new(&[b"\x00e"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.event_log().len(), 2, "both events were kept");
        assert_eq!(a.overlay(), Some(&Overlay::EventLog));
        // A pass paints before it reads, so the frame carrying the panel is
        // the next one.
        let _ = a.step(&mut Scripted::empty(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("events ·"), "the view is on the screen: {screen}");
        assert!(
            screen.contains("working → awaiting_input"),
            "and the newest event is in it: {screen}"
        );
        assert!(
            !a.status_line().contains("view.event_log"),
            "the note that stood in for this is gone: {}",
            a.status_line()
        );
    }

    /// `<C-Space> D`: the same run state `artm dash` prints, on a screen.
    #[test]
    fn leader_d_draws_the_run_states_the_stream_folded() {
        let (mut a, mut p, _g) = plain_shell();
        let run = RunId::from_parts(7, 1);
        p.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(0)))).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00D"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(matches!(a.overlay(), Some(Overlay::Dashboard(_))), "{:?}", a.overlay());
        let _ = a.step(&mut Scripted::empty(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("dashboard"), "{screen}");
        assert!(screen.contains("◐ waiting"), "the state is named, in words: {screen}");
        assert!(screen.contains("fix"), "and so is the run: {screen}");
        assert!(
            !a.status_line().contains("view.dashboard"),
            "the note that stood in for this is gone: {}",
            a.status_line()
        );
    }

    /// The structural half of the overlay rule, driven rather than reasoned
    /// about: opening one view closes the other, because there is one field.
    #[test]
    fn two_overlays_are_never_open_at_once() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        // The dashboard has the keyboard, like every list with a cursor, so
        // it is put away with `q` rather than by pressing `D` again.
        let kind = |o: Option<&Overlay>| match o {
            None => "none",
            Some(Overlay::WhichKey) => "keys",
            Some(Overlay::EventLog) => "log",
            Some(Overlay::Dashboard(_)) => "dashboard",
            Some(_) => "other",
        };
        for (keys, expect) in [
            (&b"\x00?"[..], "keys"),
            (&b"\x00e"[..], "log"),
            (&b"\x00D"[..], "dashboard"),
            (&b"q"[..], "none"),
            (&b"\x00e"[..], "log"),
            (&b"\x00?"[..], "keys"),
        ] {
            let mut driver = Scripted::new(&[keys]);
            let _ = a.step(&mut driver, &mut backend).expect("step");
            assert_eq!(kind(a.overlay()), expect, "after {keys:?}");
        }
    }

    /// Dismissal is the which-key panel's rule, and it is one rule because
    /// there is one field: the next keystroke closes whichever view is up and
    /// still does its job.
    #[test]
    fn the_next_keystroke_closes_a_view_too() {
        let (mut a, mut p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00e"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.overlay(), Some(&Overlay::EventLog));
        let _ = p.received().expect("drain what attaching sent");

        let mut driver = Scripted::new(&[b"x"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.overlay(), None, "typing closed it");
        assert!(
            p.received()
                .expect("the peer must read")
                .iter()
                .any(|m| matches!(m, ClientMsg::Input { .. })),
            "the keystroke that closed it still reached the pane"
        );
    }

    /// No panel leaves a sliver of the sidebar showing: each one either sits
    /// inside the view or starts at the screen's left edge.
    ///
    /// The key menu, centred across sidebar and view together, began eight
    /// columns into the sidebar and cut its rows mid-word.
    #[test]
    fn a_panel_covers_the_sidebar_whole_or_not_at_all() {
        let (mut a, _p, _g) = plain_shell();
        let (area, _) = Workbench::split_status(a.screen).expect("a screen");
        let view = a
            .bench
            .rects(a.screen)
            .expect("a layout")
            .into_iter()
            .find(|(r, _)| *r == PaneRole::View)
            .map(|(_, r)| r)
            .expect("a view");
        assert!(view.x > area.x, "the sidebar is up, or there is nothing to test");
        for (keys, what) in
            [(&b"\x00?"[..], "keys"), (&b"\x00e"[..], "events"), (&b"\x00:"[..], "command")]
        {
            press(&mut a, keys);
            let panel = a.panel().unwrap_or_else(|| panic!("{what}: a panel"));
            let x = panel.rect.x;
            assert!(
                x == area.x || x >= view.x,
                "{what}: starts at {x}, sidebar {}..{}",
                area.x,
                view.x
            );
            if panel.rect.w <= view.w {
                assert!(x >= view.x, "{what}: narrow enough for the view, so in it");
            }
            a.overlay = None;
            a.router.set_capture(false);
            a.router.set_mode(Mode::Insert);
        }
    }

    /// `<Esc>` is the one key that closes a view and does nothing else.
    ///
    /// The review that found this pressed `e`, `<Esc>`, `T` over an agent
    /// asking `[y/N]`: the `<Esc>` also left normal mode, and the `T` went into
    /// the agent. A `y` there would have been an answer.
    #[test]
    fn escape_closes_a_view_without_leaving_normal_mode() {
        let (mut a, mut peer, _run) = with_agent();
        a.decoder_timeout = Duration::ZERO;
        press(&mut a, b"\x00\x00");
        assert_eq!(a.router.mode(), Mode::Normal);
        press(&mut a, b"e");
        assert_eq!(a.overlay(), Some(&Overlay::EventLog));
        press(&mut a, b"\x1b");
        assert_eq!(a.overlay(), None, "the view is closed");
        assert_eq!(a.router.mode(), Mode::Normal, "and that is all the <Esc> did");
        let _ = peer.received().expect("drain");
        press(&mut a, b"y");
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Input { .. })),
            "the key after it is a command, not an answer to the agent"
        );
    }

    /// Insert mode with the sidebar focused was a dead end: every key was
    /// refused, including the `l` the refusal told you to press. Entering
    /// insert mode from there now takes you to the view, by either key.
    #[test]
    fn entering_insert_mode_from_the_sidebar_focuses_the_view() {
        for (how, keys) in [("<Esc>", &b"\x1b"[..]), ("the mode switch", &b"\x00\x00"[..])] {
            let (mut a, mut peer, _run) = with_agent();
            a.decoder_timeout = Duration::ZERO;
            press(&mut a, b"\x00h");
            assert_eq!(a.workbench().focus(), PaneRole::Tree, "{how}: the sidebar has it");
            assert_eq!(a.router.mode(), Mode::Normal, "{how}: and focusing it left insert");
            press(&mut a, keys);
            assert_eq!(a.router.mode(), Mode::Insert, "{how}");
            assert_eq!(a.workbench().focus(), PaneRole::View, "{how}: typing goes to the view");
            let _ = peer.received().expect("drain");
            press(&mut a, b"n");
            assert!(
                peer.received()
                    .expect("decode")
                    .iter()
                    .any(|m| matches!(m, ClientMsg::Input { .. })),
                "{how}: so a key is typing, not a refusal"
            );
        }
    }

    /// From insert mode the `<Esc>` would have gone to the pane itself.
    #[test]
    fn escape_that_closes_a_view_from_insert_mode_reaches_no_pane() {
        let (mut a, mut peer, _g) = plain_shell();
        a.decoder_timeout = Duration::ZERO;
        press(&mut a, b"\x00e");
        assert_eq!(a.overlay(), Some(&Overlay::EventLog));
        let _ = peer.received().expect("drain what attaching sent");
        press(&mut a, b"\x1b");
        assert_eq!(a.overlay(), None);
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Input { .. })),
            "the <Esc> was spent on the view"
        );
    }

    /// `<C-Space> T` is still a promise. It stays a named note rather than an
    /// empty box, because no protocol message carries a transcript: see
    /// `SPEC.md`.
    #[test]
    fn the_transcript_view_still_names_itself_because_nothing_carries_one() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00T"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.overlay(), None, "nothing is drawn for it");
        assert!(a.note_text().contains("cannot be shown here yet"), "{}", a.note_text());
        assert!(!a.note_text().contains("view.transcript"), "in words, not the action's name");
    }

    // ------------------------------------------------------- scrolling back

    /// A daemon-side grid that has printed sixty lines, so there is history
    /// behind it to serve.
    fn shell_with_history() -> Grid {
        let mut g = Grid::new(Size::new(60, 39), Limits::default());
        for i in 0..60 {
            g.feed(format!("line {i}\r\n").as_bytes());
        }
        g
    }

    /// Two taps of `<C-Space>` reach normal mode — one tap is the one-shot
    /// leader chord — and `[` is copy mode, where the scroll bindings live.
    ///
    /// `[` is followed by `x`, which copy mode binds nothing to, so the helper
    /// enters the mode and moves nothing. `[` used to be the front of longer
    /// chords and wait for that key; it fires on its own now, and the `x` is
    /// harmless either way.
    fn into_copy_mode(a: &mut Attachment<Loopback>, backend: &mut NullBackend) {
        let mut driver = Scripted::new(&[b"\x00", b"\x00", b"[", b"x"]);
        for _ in 0..4 {
            a.step(&mut driver, backend).expect("step");
        }
        assert_eq!(a.router.mode(), Mode::Copy);
    }

    /// The client half of gap 3, end to end: a key that was bound to nothing
    /// now asks for rows above the viewport, and the daemon's answer is drawn.
    #[test]
    fn paging_up_in_copy_mode_asks_for_history_and_draws_what_comes_back() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        let _ = peer.received();

        // `<C-u>`, which has been in the keymap since the first commit.
        let mut driver = Scripted::new(&[b"\x15"]);
        a.step(&mut driver, &mut backend).expect("step");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(
                m,
                ClientMsg::Scroll { pane, to: ScrollTarget::Lines(-20) } if *pane == pane_id(0)
            )),
            "a half page of a 39-row pane is 20 lines: {sent:?}"
        );

        // The daemon answers with the window, and it is what gets drawn.
        let rows = i64::from(g.size().rows);
        let window = g.snapshot_window(
            artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols },
            g.size().rows,
        );
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        // A key this mode binds to nothing, so the pass absorbs the snapshot and
        // changes nothing else. An exhausted `Scripted` reads as a terminal that
        // vanished, which ends the attachment, so a pass that has to stay live
        // needs a key in it.
        let mut driver = Scripted::new(&[b"z"]);
        a.step(&mut driver, &mut backend).expect("step");

        assert_eq!(a.scrolled_back(), Some(20));
        let first = g.line_text(-20).unwrap_or_default().trim_end().to_owned();
        assert!(!first.is_empty(), "the fixture must have history");
        let drawn = (0..SCREEN.rows).any(|r| a.painter().row_text(r).contains(&first));
        assert!(drawn, "the window's first line must appear on the composed screen");
        assert!(a.status_line().contains("20 lines back"), "{}", a.status_line());
        // The live cursor is not on this screen, and copy mode's is: it moved
        // by the same half page the view did, so it is on the same row of the
        // terminal it was on before the key — which is what makes `<C-u>` read
        // as paging rather than as the cursor and the screen sliding apart.
        let (role, pos, shape, visible) = a.cursor().expect("copy mode has a cursor of its own");
        assert_eq!(role, PaneRole::View);
        assert_eq!(shape, artm_grid::CursorShape::Block);
        assert!(visible);
        assert_eq!(pos.row, SCREEN.rows.min(g.size().rows) - 1, "the row it was already on");
    }

    /// Leaving copy mode is how you get back, and it must not need a round trip
    /// to take effect: the next key goes to the shell, so the screen has to be
    /// the shell's again before it does.
    #[test]
    fn leaving_copy_mode_returns_to_the_live_viewport_at_once() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        // Standing in for the `Scroll` the window below answers.
        a.mirror.want_window(pane_id(0));

        let rows = i64::from(g.size().rows);
        let window = g.snapshot_window(
            artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols },
            g.size().rows,
        );
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        let _ = peer.received();

        // The window and the key arrive in one pass: the wire is absorbed
        // first, so the view is scrolled back by the time `q` is dispatched.
        let mut driver = Scripted::new(&[b"q"]);
        a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.router.mode(), Mode::Insert);
        assert_eq!(a.scrolled_back(), None, "the view is live before the reply arrives");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Bottom, .. })),
            "and the daemon is told, so its idea of this client's view matches: {sent:?}"
        );
    }

    /// `g g` and `G` were bound to nothing too. They are view movements, not
    /// copy mode's cursor: the cursor and its motions are the next thing to
    /// build on this, and nothing here pretends to be them.
    #[test]
    fn the_top_and_bottom_bindings_ask_for_the_ends_of_the_history() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        let _ = peer.received();

        let mut driver = Scripted::new(&[b"g", b"g", b"G"]);
        for _ in 0..3 {
            a.step(&mut driver, &mut backend).expect("step");
        }
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Top, .. })),
            "{sent:?}"
        );
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Bottom, .. })),
            "{sent:?}"
        );
    }

    /// A full-screen program starting under a scrolled view ends the scroll on
    /// both sides. Nothing is archived while the alternate screen is up, so a
    /// client that kept its window would draw the shell's old output over a
    /// running editor forever, with the daemon refusing every refresh.
    #[test]
    fn a_pane_going_to_the_alternate_screen_ends_a_scroll_rather_than_freezing_it() {
        let mut g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        // Standing in for the `Scroll` the window below answers.
        a.mirror.want_window(pane_id(0));

        let rows = i64::from(g.size().rows);
        let window = g.snapshot_window(
            artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols },
            g.size().rows,
        );
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        let mut driver = Scripted::new(&[b"z"]);
        a.step(&mut driver, &mut backend).expect("step");
        assert_eq!(a.scrolled_back(), Some(20));
        let _ = peer.received();

        // What an editor writes when it takes the screen, arriving as a delta.
        g.feed(b"\x1b[?1049h\x1b[2J\x1b[Hediting");
        peer.say(&DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane_id(0), g.take_delta())],
            focus: pane_id(0),
        })
        .unwrap();
        let mut driver = Scripted::new(&[b"z"]);
        a.step(&mut driver, &mut backend).expect("step");

        assert_eq!(a.scrolled_back(), None, "the window is gone, not merely stale");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Bottom, .. })),
            "and the daemon is told, so the two agree about where this client is: {sent:?}"
        );
    }

    /// Every delta under a window stales it again, and each one used to send
    /// another `Scroll { Lines(0) }`. One is asked for until a window answers.
    #[test]
    fn a_stale_window_is_refreshed_once_until_the_refresh_arrives() {
        let mut g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        a.mirror.want_window(pane_id(0));
        let rows = i64::from(g.size().rows);
        let region = artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols };
        let window = g.snapshot_window(region, g.size().rows);
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        a.step(&mut Scripted::new(&[b"z"]), &mut backend).expect("step");
        assert_eq!(a.scrolled_back(), Some(20));
        let _ = peer.received();

        for i in 0..3 {
            g.feed(format!("more {i}\r\n").as_bytes());
            peer.say(&DaemonMsg::FrameDelta {
                epoch: 1,
                panes: vec![(pane_id(0), g.take_delta())],
                focus: pane_id(0),
            })
            .unwrap();
        }
        a.step(&mut Scripted::new(&[b"z"]), &mut backend).expect("step");
        let refreshes = |sent: &[ClientMsg]| {
            sent.iter()
                .filter(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Lines(0), .. }))
                .count()
        };
        assert_eq!(refreshes(&peer.received().expect("decode")), 1);

        // The refresh arrives; the next delta under it may ask again.
        let window = g.snapshot_window(region, g.size().rows);
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        g.feed(b"again\r\n");
        peer.say(&DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane_id(0), g.take_delta())],
            focus: pane_id(0),
        })
        .unwrap();
        a.step(&mut Scripted::new(&[b"z"]), &mut backend).expect("step");
        assert_eq!(refreshes(&peer.received().expect("decode")), 1);
    }

    /// Going back to the bottom while a scroll is still unanswered: the window
    /// that answers it lands after the user has left history, and must not put
    /// the pane back into it.
    #[test]
    fn a_window_answering_an_abandoned_scroll_does_not_scroll_the_view_back() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        into_copy_mode(&mut a, &mut backend);
        // `<C-u>` asks for history; `q` leaves before the answer arrives.
        a.step(&mut Scripted::new(&[b"\x15"]), &mut backend).expect("step");
        a.step(&mut Scripted::new(&[b"q"]), &mut backend).expect("step");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Scroll { to: ScrollTarget::Bottom, .. })),
            "the in-flight scroll is undone on the daemon's side too: {sent:?}"
        );
        let rows = i64::from(g.size().rows);
        let window = g.snapshot_window(
            artm_core::Region { top: -20, bot: rows - 20, left: 0, right: g.size().cols },
            g.size().rows,
        );
        peer.say(&DaemonMsg::Snapshot { pane: pane_id(0), grid: Box::new(window) }).unwrap();
        a.step(&mut Scripted::new(&[b"a"]), &mut backend).expect("step");
        assert_eq!(a.scrolled_back(), None, "the late window is dropped");
    }

    /// A refusal from the daemon — the alternate screen is the one left — is a
    /// sentence on the status row and not the end of the attachment.
    #[test]
    fn a_refused_scroll_is_reported_and_the_session_survives_it() {
        let g = shell_with_history();
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let mut backend = NullBackend::new(SCREEN);
        peer.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::InvalidRequest,
            text: "pane is on the alternate screen".into(),
        })
        .unwrap();
        let mut driver = Scripted::empty();
        a.step(&mut driver, &mut backend).expect("step");
        assert!(
            a.note_text().to_owned().contains("alternate screen"),
            "{}",
            a.note_text().to_owned()
        );
        assert_eq!(a.scrolled_back(), None);
    }

    /// A terminal too small for a box is left alone rather than drawn into,
    /// which is the same answer [`Attachment::paint`] gives for a layout that
    /// does not fit. The flag still flips, so growing the terminal shows the
    /// panel the user asked for.
    #[test]
    fn a_terminal_too_small_for_the_panel_draws_none_rather_than_a_broken_box() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00?"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open());

        a.screen = Size::new(crate::workbench::MIN_COLS, crate::workbench::MIN_ROWS);
        assert!(a.panel().is_some(), "the smallest layout artm draws still explains itself");
        a.screen = Size::new(20, 6);
        assert!(a.panel().is_none(), "below the layout's own minimum there is nothing to draw on");
    }

    // -------------------------------------------- the session's own layout

    /// The layout keys went on 2026-12-28: the client draws one view, so a
    /// split made a pane nobody could see. Every one of them is unbound now,
    /// and pressing it sends the daemon nothing at all.
    #[test]
    fn the_removed_layout_keys_send_nothing() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, None)], &[(pane_id(0), &g)]);
        a.harnesses = vec!["claude".to_owned()];
        let _ = peer.received();
        for key in [b"s", b"v", b"S", b"V", b"x", b"o", b"z", b"H", b"J", b"K", b"L", b"r"] {
            pump_keys(&mut a, &[b"\x00", key]);
            let sent = peer.received().expect("decode");
            assert!(
                !sent.iter().any(|m| matches!(
                    m,
                    ClientMsg::SetLayout { .. }
                        | ClientMsg::SpawnHarness { .. }
                        | ClientMsg::SpawnWith { .. }
                )),
                "{} sent {sent:?}",
                String::from_utf8_lossy(key)
            );
            assert_eq!(a.router.mode(), Mode::Insert, "and entered no mode");
        }
        // The loop is live and reading keys: one that is still bound works.
        pump_keys(&mut a, &[b"\x00", b"t"]);
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::SetLayout { op: LayoutOp::NewWindow, .. })),
            "t still asks for a tab"
        );
    }

    /// A shell that exits beside a live pane takes its pane with it, and the
    /// client says so when the layout without it arrives: the daemon's only
    /// word was the exit, and a split that vanishes with no word is a split
    /// the user goes looking for.
    #[test]
    fn a_pane_closed_with_its_shell_is_named_when_the_layout_drops_it() {
        let g0 = grid_with("alive", Size::new(60, 39));
        let g1 = grid_with("exiting", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, None)], &[(pane_id(0), &g0), (pane_id(1), &g1)]);
        let mut backend = NullBackend::new(SCREEN);
        peer.say(&DaemonMsg::PaneExit { pane: pane_id(1), code: Some(0), signal: None })
            .expect("say");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 2,
        })
        .expect("say");
        let mut wire = Scripted::wire_only();
        let _ = a.step(&mut wire, &mut backend).expect("step");
        let _ = a.step(&mut wire, &mut backend).expect("step");
        assert!(
            a.note_text().contains(&format!("pane {} closed with its shell", pane_id(1))),
            "{}",
            a.note_text()
        );
    }

    /// `Q` asks before it ends every agent and every shell in the project.
    ///
    /// The trap this closes: `q` leaves the mode in five modes, so the reflex
    /// being trained is *press q to get out*, and its shifted neighbour used to
    /// destroy the whole project on one keystroke with nothing in between.
    #[test]
    fn q_asks_before_it_kills_the_project() {
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[(pane_id(0), &g)]);
        let _ = peer.received();

        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[b"\x00\x00", b"Q"]);
        let mut exit = None;
        for _ in 0..2 {
            exit = exit.or(a.step(&mut driver, &mut backend).expect("step"));
        }
        assert_eq!(exit, None, "nothing has been destroyed, so nothing has ended");
        let q = question(&a).expect("a project with something alive in it is asked about");
        assert!(q.contains("kill project"), "the question names the project: {q:?}");
        assert!(
            peer.received()
                .expect("decode")
                .iter()
                .all(|m| !matches!(m, ClientMsg::KillSession { .. })),
            "and nothing is sent until the answer is yes"
        );

        let (exit, _b) = drive(&mut a, &[b"y"]);
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::KillSession { .. })),
            "yes sends it: {sent:?}"
        );
        assert_eq!(
            exit,
            Exit::SessionKilled,
            "and the attachment ends, because there is nothing left to look at"
        );
    }

    /// `w` and `W` move the sidebar's cursor, for the same reason
    /// `pane.focus_*` moves this client's focus: the client draws one pane at a
    /// time and the cursor is what chooses it. A `LayoutOp::Focus` here would
    /// move a focus nothing on this screen follows.
    #[test]
    fn pane_next_moves_the_cursor_rather_than_the_sessions_focus() {
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, None)], &[(pane_id(0), &g)]);
        let _ = peer.received();
        let before = a.workbench().view_pane();
        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"w"]);
        let sent = peer.received().expect("decode");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::SetLayout { .. })),
            "the session's own focus is not this client's to move: {sent:?}"
        );
        assert_ne!(a.workbench().view_pane(), before, "but the cursor moved");
    }

    /// `<C-w> +` means *taller* — vim's spelling, which the keymap copies —
    /// and the daemon's rule is that a pane grows when the direction and the
    /// sign agree. So "taller" goes out as `Down` with a positive delta, not
    /// as `Up`. Get this backwards and every `+` shrinks the pane.
    #[test]
    fn a_resize_in_the_view_moves_the_sessions_divider_in_vims_sense() {
        let g = grid_with("$ ", Size::new(60, 39));
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, None)], &[(pane_id(0), &g)]);
        let _ = peer.received();
        // Into normal mode, focus the view, then `<C-w> +`.
        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"l", b"\x17", b"+"]);
        let op = peer
            .received()
            .expect("decode")
            .iter()
            .find_map(|m| match m {
                ClientMsg::SetLayout { op: LayoutOp::Resize { pane, dir, delta }, .. } => {
                    Some((*pane, *dir, *delta))
                }
                _ => None,
            })
            .expect("a resize must reach the daemon");
        assert_eq!(op.1, Dir::Down, "taller is `Down` plus a positive delta");
        assert!(op.2 > 0, "and the sign is what makes it grow: {op:?}");
    }

    /// The sidebar's own boundary is still the sidebar's: it is this client's
    /// and nobody else's, so resizing it must not reach the daemon at all.
    #[test]
    fn a_resize_in_the_sidebar_stays_in_this_client() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received();
        let (_exit, _b) = drive(&mut a, &[b"\x00\x00", b"h", b"\x17", b">"]);
        assert!(
            !peer
                .received()
                .expect("decode")
                .iter()
                .any(|m| matches!(m, ClientMsg::SetLayout { .. })),
            "the sidebar's width is not the session's layout"
        );
    }
    /// `keymap.which_key_delay` was configured and read by nothing. Half a
    /// chord, and the keys draw themselves without being asked.
    #[test]
    fn a_half_typed_chord_raises_the_panel_on_its_own_after_the_delay() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        // The delay as a test can observe it. A chord has no deadline, so the
        // panel needs no head start on `keymap.timeout`.
        a.chord_hint_after = Duration::ZERO;
        let mut driver = Scripted::new(&[b"\x00"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.help_is_open(), "nobody asked for the panel and it is up");
        assert!(a.router.in_oneshot(), "and the chord is still waiting for its next key");

        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(
            screen.contains("keys · <C-Space> …"),
            "the panel names the chord it is answering: {screen}"
        );
        assert!(
            screen.contains("move to the pane below"),
            "and shows what may follow it: {screen}"
        );
    }

    /// A lone `<Esc>` leaves the decoder mid-sequence, which is "pending" to
    /// the router and is not a half-typed chord. Without this distinction the
    /// panel appeared after every press of `<Esc>` and vanished again.
    #[test]
    fn an_escape_waiting_on_the_decoder_does_not_raise_the_panel() {
        let (mut a, _p, _g) = plain_shell();
        let mut backend = NullBackend::new(SCREEN);
        a.chord_hint_after = Duration::ZERO;
        let mut driver = Scripted::new(&[b"\x1b"]);
        let _ = a.step(&mut driver, &mut backend).expect("step");
        assert!(a.router.is_pending(), "the decoder is holding it");
        assert!(!a.help_is_open(), "but there is no chord to explain");
    }

    // ------------------------------------------------------- the line editor

    /// A run in the roster, listed, with the cursor on it.
    fn with_agent() -> (Attachment<Loopback>, Peer, RunId) {
        let run = RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, None), pane(1, Some(run))], &[]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(1)))).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        // Put there by hand: a waiting agent never takes the cursor.
        a.tree.select_agent(run);
        a.follow_selection();
        assert_eq!(a.selected_run(), Some(run));
        let _ = peer.received().expect("drain the attach");
        (a, peer, run)
    }

    /// One pass of the loop with `keys` typed into it.
    fn press(a: &mut Attachment<Loopback>, keys: &[u8]) {
        let mut backend = NullBackend::new(SCREEN);
        let mut driver = Scripted::new(&[keys]);
        let _ = a.step(&mut driver, &mut backend).expect("the loop must not fail");
    }

    /// The whole of `run.set_label`: the key opens the prompt, the typing goes
    /// into the buffer and **not** to the pane, and `<CR>` sends the rename.
    #[test]
    fn the_label_key_opens_a_prompt_that_takes_the_typing_and_sends_a_rename() {
        let (mut a, mut peer, run) = with_agent();
        press(&mut a, b"\x00m");
        assert!(a.overlay_has_keyboard(), "the prompt has the keyboard");
        assert_eq!(a.prompt_text().as_deref(), Some("fix"), "and starts from the label it renames");

        press(&mut a, b"ed");
        assert_eq!(a.prompt_text().as_deref(), Some("fixed"));
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Input { .. })),
            "nothing the user typed may reach the pane behind the box"
        );

        press(&mut a, b"\r");
        assert_eq!(a.prompt_text(), None, "the prompt is gone");
        assert!(!a.overlay_has_keyboard(), "and the keyboard is back");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::RunControl { run: r, action }
                if *r == run && *action == RunAction::SetLabel { label: "fixed".to_owned() })),
            "{sent:?}"
        );
    }

    /// `<Esc>` abandons, and nothing at all goes out — not the rename, and not
    /// the `<Esc>` that the passthrough list would otherwise have given the
    /// pane.
    #[test]
    fn escape_abandons_a_prompt_and_sends_nothing() {
        let (mut a, mut peer, _run) = with_agent();
        press(&mut a, b"\x00m");
        press(&mut a, b"whatever");
        assert_eq!(a.prompt_text().as_deref(), Some("fixwhatever"));
        let _ = peer.received().expect("decode");

        // A lone `<Esc>` is held by the decoder until a sequence can be ruled
        // out; the chord timeout is what releases it, here shortened so the
        // test does not sleep.
        a.decoder_timeout = Duration::ZERO;
        press(&mut a, b"\x1b");
        assert_eq!(a.prompt_text(), None, "the prompt is gone");
        assert!(!a.overlay_has_keyboard());
        assert_eq!(
            peer.received().expect("decode"),
            Vec::new(),
            "an abandoned prompt sends nothing of any kind"
        );
    }

    /// The prompt's title and the note after it name the run by the label the
    /// sidebar shows, not by `run:N`, which appears nowhere else on screen.
    #[test]
    fn the_send_prompt_names_the_agent_by_its_label() {
        let (mut a, _peer, _run) = with_agent();
        press(&mut a, b"\x00p");
        match a.overlay() {
            Some(Overlay::Prompt { prompt, .. }) => {
                assert_eq!(prompt.caption(), "send to fix");
            }
            other => panic!("the prompt is open: {other:?}"),
        }
        press(&mut a, b"yes\r");
        assert_eq!(a.note_text(), "sent to fix");
    }

    /// Typing an answer to an agent, which is what `run.send_prompt` means
    /// here: the agent is a process in a pty, so the prompt is an `Input` to
    /// its pane with a `<CR>` after it.
    #[test]
    fn the_send_prompt_key_types_the_line_into_the_agents_own_pane() {
        let (mut a, mut peer, _run) = with_agent();
        press(&mut a, b"\x00p");
        assert!(a.overlay_has_keyboard());
        press(&mut a, b"yes");
        press(&mut a, b"\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::Input { pane, bytes }
                if *pane == pane_id(1) && bytes == b"yes\r")),
            "the line and the key that submits it: {sent:?}"
        );
    }

    /// The protocol has no broadcast, and a client-side one would be a quiet
    /// partial. The key says so rather than sending a few of them.
    #[test]
    fn broadcast_is_refused_by_name_rather_than_half_done() {
        let (mut a, mut peer, _run) = with_agent();
        press(&mut a, b"\x00b");
        assert!(a.prompt_text().is_none(), "no prompt: there is nothing to type it into");
        assert!(a.note_text().contains("broadcast is refused"), "{}", a.note_text());
        assert!(
            a.note_text().contains("this session"),
            "and names what is missing: {}",
            a.note_text()
        );
        assert_eq!(peer.received().expect("decode"), Vec::new(), "and nothing went out");
    }

    /// `session.new`: the prompt names it, the daemon makes it, and the client
    /// follows the answer with an attach of its own — because `CreateSession`
    /// is answered with the session it made and leaves the attachment alone.
    #[test]
    fn the_new_session_key_names_a_session_and_then_moves_this_client_to_it() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00O");
        assert_eq!(a.prompt_text().as_deref(), Some(""), "an empty field, waiting for a name");
        press(&mut a, b"review");
        press(&mut a, b"\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::CreateSession { name, branch, .. }
                if name.as_deref() == Some("review") && branch.is_none())),
            "{sent:?}"
        );

        let token = sent
            .iter()
            .find_map(|m| match m {
                ClientMsg::Ping { token } => Some(*token),
                _ => None,
            })
            .expect("a fence goes out ahead of the CreateSession");
        let shown = a.session;

        // Before the fence: answers to older requests. Neither an error nor a
        // rebuild of the session shown may consume the follow.
        let mut backend = NullBackend::new(SCREEN);
        peer.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::InvalidRequest,
            text: "an older refusal".to_owned(),
        })
        .expect("say");
        peer.say(&DaemonMsg::Attached {
            session: Box::new(snapshot(vec![pane(0, None)])),
            epoch: 1,
        })
        .expect("say");
        peer.say(&DaemonMsg::Pong { token }).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Attach { .. })),
            "nothing has answered the CreateSession yet"
        );

        let made = SessionId::from_parts(2, 1);
        let mut snap = snapshot(vec![pane(4, None)]);
        snap.summary.id = made;
        snap.summary.name = "review".to_owned();
        peer.say(&DaemonMsg::Attached { session: Box::new(snap.clone()), epoch: 1 }).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter()
                .any(|m| matches!(m, ClientMsg::Attach { session, .. } if *session == Some(made))),
            "the reply alone does not move the frames: {sent:?}"
        );
        assert_eq!(a.session, shown, "and is not adopted: the daemon still streams the old one");

        // The answer to the `Attach` is what moves the client.
        peer.say(&DaemonMsg::Attached { session: Box::new(snap), epoch: 2 }).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert_eq!(a.session, Some(made));
    }

    /// The error that answers a fenced `CreateSession` disarms the follow, and
    /// an `Attached` for a session nobody asked for is neither followed nor
    /// adopted.
    #[test]
    fn a_refused_new_session_is_not_followed_and_a_stray_attached_is_ignored() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00O");
        press(&mut a, b"review\r");
        let token = peer
            .received()
            .expect("decode")
            .iter()
            .find_map(|m| match m {
                ClientMsg::Ping { token } => Some(*token),
                _ => None,
            })
            .expect("a fence");
        let shown = a.session;
        let mut backend = NullBackend::new(SCREEN);
        peer.say(&DaemonMsg::Pong { token }).expect("say");
        peer.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::AlreadyExists,
            text: "a session named review exists".to_owned(),
        })
        .expect("say");
        let mut stray = snapshot(vec![pane(4, None)]);
        stray.summary.id = SessionId::from_parts(3, 1);
        peer.say(&DaemonMsg::Attached { session: Box::new(stray), epoch: 1 }).expect("say");
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Attach { .. })),
            "a refused session is not followed"
        );
        assert_eq!(a.session, shown, "and a stray Attached is not adopted");
    }

    /// The two branch-taking keys. The daemon refuses a worktree today and says
    /// so itself; what this asserts is that the client asks for the right
    /// thing, which is the half this crate owns.
    #[test]
    fn the_worktree_keys_put_the_branch_they_were_given_on_the_wire() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00F");
        press(&mut a, b"fix/parser\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::CreateSession { branch, .. }
                if branch.as_deref() == Some("fix/parser"))),
            "{sent:?}"
        );

        a.harnesses = vec!["claude".to_owned()];
        press(&mut a, b"\x00G");
        press(&mut a, b"fix/lexer\r");
        assert!(a.prompt_text().is_some(), "then the task line, as for `g`");
        press(&mut a, b"tidy the lexer\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::SpawnWith { harness, branch, task, .. }
                if harness == "claude" && branch.as_deref() == Some("fix/lexer")
                    && task.as_deref() == Some("tidy the lexer"))),
            "{sent:?}"
        );
        assert_eq!(a.note_text(), "started tidy the lexer on fix/lexer (background)");
    }

    /// An empty branch is refused here rather than sent: the daemon would
    /// answer a blank branch with a git error, which names the wrong thing.
    #[test]
    fn a_worktree_prompt_with_nothing_in_it_sends_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00F");
        press(&mut a, b"\r");
        assert!(a.note_text().contains("branch name"), "{}", a.note_text());
        assert_eq!(peer.received().expect("decode"), Vec::new());
    }

    // ---------------------------------------------------------- command mode

    /// The mode and its prompt are one event, so there is no window in which
    /// `:` is a mode with nothing in it — which is what made it a one-way door.
    #[test]
    fn the_colon_key_opens_a_command_line_rather_than_an_empty_mode() {
        let (mut a, _p, _g) = plain_shell();
        press(&mut a, b"\x00\x00:");
        assert_eq!(a.router.mode(), Mode::Command);
        assert_eq!(a.prompt_text().as_deref(), Some(""));
        assert!(a.overlay_has_keyboard());
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("command"), "the box names itself: {screen}");
        assert!(screen.contains(":detach"), "and the commands it takes: {screen}");
    }

    /// A command runs the action it is named after, so there is one
    /// implementation per thing artm does.
    #[test]
    fn a_command_runs_the_action_it_is_spelled_as() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00\x00:");
        press(&mut a, b"detach\r");
        assert_eq!(a.exit, Some(Exit::Detached));
        let sent = peer.received().expect("decode");
        assert!(sent.iter().any(|m| matches!(m, ClientMsg::Detach)), "{sent:?}");
    }

    /// Anything not in the list is refused **by name**, with the list, and the
    /// mode is left behind rather than stuck.
    #[test]
    fn an_unknown_command_is_refused_by_name_and_leaves_the_mode() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00\x00:");
        press(&mut a, b"wq\r");
        assert!(a.note_text().contains(":wq"), "the command is named: {}", a.note_text());
        assert!(
            a.note_text().contains(":detach"),
            "and so are the ones that exist: {}",
            a.note_text()
        );
        assert_eq!(a.router.mode(), Mode::Normal, "a command line is not a mode to be stuck in");
        assert_eq!(peer.received().expect("decode"), Vec::new());
    }

    /// The one place this differs from vim on purpose: the runs are the
    /// daemon's and must outlive the client.
    #[test]
    fn colon_q_detaches_rather_than_killing_anything() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00\x00:");
        press(&mut a, b"q\r");
        let sent = peer.received().expect("decode");
        assert!(sent.iter().any(|m| matches!(m, ClientMsg::Detach)), "{sent:?}");
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::KillSession { .. })),
            "the most expensive typo in the product: {sent:?}"
        );
    }

    // -------------------------------------------------------- the list picker

    /// `<C-Space> a` offers the roster rather than focusing the sidebar, and
    /// `<CR>` puts the cursor on the agent it was on.
    #[test]
    fn the_agent_picker_lists_the_roster_and_enter_selects_the_row() {
        let (mut a, mut peer, run) = with_agent();
        let second = RunId::from_parts(8, 1);
        peer.say(&DaemonMsg::Events(waiting_events(5, second, pane_id(0)))).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");

        press(&mut a, b"\x00a");
        let rows = a.picker_rows().expect("a picker is open");
        assert_eq!(rows.len(), 2, "every agent in the roster: {rows:?}");
        assert!(a.overlay_has_keyboard());
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("agents"), "the box is on the screen: {screen}");

        // Down one and take it: whichever row that is, the cursor follows it
        // and the picker is gone.
        let before = a.selected_run().expect("a run was selected");
        assert_eq!(before, run, "the picker opened on the agent the cursor was on");
        press(&mut a, b"j");
        press(&mut a, b"\r");
        assert!(a.picker_rows().is_none(), "the picker is gone");
        assert_ne!(a.selected_run(), Some(before), "and the cursor moved to the row taken");
        assert_eq!(a.bench.focus(), PaneRole::View, "focus goes where the answer is typed");
    }

    /// Nothing to choose from is a sentence rather than an empty box, and
    /// `<CR>` on it does nothing but close.
    #[test]
    fn an_agent_picker_with_no_agents_says_so_and_takes_nothing() {
        let (mut a, mut peer, _g) = plain_shell();
        let _ = peer.received().expect("drain the attach");
        press(&mut a, b"\x00a");
        assert_eq!(a.picker_rows().as_deref(), Some(&[][..]));
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("nothing to choose from"), "{screen}");
        press(&mut a, b"\r");
        assert!(a.picker_rows().is_none());
        assert_eq!(peer.received().expect("decode"), Vec::new());
    }

    /// The session picker takes a row by attaching to it, which is the same
    /// gesture `<CR>` on a project is — and the same one keystroke of cost.
    #[test]
    fn the_session_picker_attaches_to_the_row_it_takes() {
        let (mut a, mut peer, _g) = plain_shell();
        let other = SessionId::from_parts(2, 1);
        a.set_spaces(&[
            SessionSummary { name: "work".to_owned(), ..snapshot(Vec::new()).summary },
            SessionSummary { id: other, name: "other".to_owned(), ..snapshot(Vec::new()).summary },
        ]);
        let _ = peer.received().expect("drain the attach");

        press(&mut a, b"\x00P");
        let rows = a.picker_rows().expect("a picker is open");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].contains("work"), "the attached session is first: {rows:?}");
        // Said in words, not with a `▸` that reads as a second cursor.
        assert!(rows.iter().all(|r| !r.contains('\u{25b8}')), "{rows:?}");
        assert!(rows[0].trim_end().ends_with("\u{b7} here"), "{rows:?}");
        assert!(!rows[1].contains("here"), "{rows:?}");
        press(&mut a, b"j");
        press(&mut a, b"\r");
        let sent = peer.received().expect("decode");
        assert!(
            sent.iter()
                .any(|m| matches!(m, ClientMsg::Attach { session, .. } if *session == Some(other))),
            "{sent:?}"
        );
    }

    /// The two the client cannot serve keep the sidebar, and say which it is
    /// and why rather than opening an empty box.
    #[test]
    fn the_two_pickers_with_no_rows_to_draw_still_point_at_the_sidebar() {
        let (mut a, _p, _g) = plain_shell();
        // Not bound by default any more -- a key whose only answer is that it
        // does nothing does not belong in the which-key panel -- so reached as
        // a user who bound them would reach them.
        for action in ["workspace.picker", "worktree.picker"] {
            a.bench.focus_role(PaneRole::View);
            a.action(action, 1).expect("the action must not fail");
            assert!(a.picker_rows().is_none(), "no box for {action}");
            assert_eq!(a.bench.focus(), PaneRole::Tree, "the sidebar is the chooser");
            assert!(a.note_text().contains("sidebar is the chooser"), "{}", a.note_text());
        }
    }

    /// One overlay at a time, which is what makes it an `Option` of an enum
    /// rather than a flag each: a prompt and the keymap must not both be up.
    #[test]
    fn opening_a_prompt_closes_the_which_key_panel() {
        let (mut a, _p, run) = with_agent();
        press(&mut a, b"\x00?");
        assert!(a.help_is_open());
        press(&mut a, b"\x00m");
        assert!(!a.help_is_open(), "the panel went when the prompt arrived");
        assert_eq!(a.prompt_text().as_deref(), Some("fix"));
        assert_eq!(a.selected_run(), Some(run));

        // And the other way round: a panel cannot open over a prompt, because
        // the prompt has the keyboard and `?` is a character in a label.
        press(&mut a, b"?");
        assert!(!a.help_is_open());
        assert_eq!(a.prompt_text().as_deref(), Some("fix?"));
    }

    /// The unified invariant, across both kinds of overlay: the five variants
    /// are one field, so a prompt replaces a *view* exactly as it replaces the
    /// keymap — and it arrives with the keyboard, which the view it replaced
    /// never had.
    ///
    /// Two designs met here, one per kind of overlay, and this is the test that
    /// would fail if they were ever pulled apart into a flag each: the event log
    /// would still be drawn, under a prompt, with the painter showing whichever
    /// of the two it was handed.
    #[test]
    fn a_prompt_replaces_a_view_and_arrives_with_the_keyboard() {
        let (mut a, mut peer, _run) = with_agent();
        press(&mut a, b"\x00e");
        assert_eq!(a.overlay(), Some(&Overlay::EventLog));
        assert!(!a.overlay_has_keyboard(), "a view is read, not typed into");
        let _ = peer.received().expect("drain");

        press(&mut a, b"\x00m");
        assert!(matches!(a.overlay(), Some(Overlay::Prompt { .. })), "{:?}", a.overlay());
        assert!(a.overlay_has_keyboard(), "and it took the keyboard with it");
        // Which is the half a second flag would not have caught: with the log
        // gone, what is drawn is the prompt, and what is typed goes into it.
        press(&mut a, b"ed");
        assert_eq!(a.prompt_text().as_deref(), Some("fixed"));
        assert!(
            !peer.received().expect("decode").iter().any(|m| matches!(m, ClientMsg::Input { .. })),
            "nothing of it reached the pane"
        );
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");
        let screen: String = (0..SCREEN.rows).map(|r| a.painter().row_text(r)).collect();
        assert!(screen.contains("> fixed"), "the prompt is what is on the screen: {screen}");
        assert!(!screen.contains("events ·"), "and the log is not: {screen}");
    }

    /// The colour the one waiting row's glyph is drawn in, anywhere on the
    /// screen.
    ///
    /// Searched for rather than addressed, because where the sidebar puts the
    /// row is the sidebar's business and this test is about the palette.
    fn attention_colour(a: &Attachment<Loopback>) -> Option<u8> {
        let glyph = crate::status::RowStatus::Awaiting.glyph();
        // The sidebar's own rect, not the whole screen: the status bar draws
        // the same glyph in its run counts, as plain chrome, and a search that
        // started at row zero would read the status bar's `None` and call the
        // palette broken.
        let rect = a.workbench().content_rect(SCREEN, PaneRole::Tree).expect("the sidebar");
        for r in 0..rect.h {
            let row = a.painter().row_styled(rect.y.saturating_add(r));
            if let Some((_, fg)) = row
                .into_iter()
                .skip(usize::from(rect.x))
                .take(usize::from(rect.w))
                .find(|(c, _)| *c == glyph)
            {
                return fg;
            }
        }
        panic!(
            "the waiting row is not in the sidebar: {:?}",
            a.tree().render(&a.tree_view(), rect.w, rect.h)
        );
    }

    /// The thing the appearance pass said its first caller would most easily
    /// miss, and it was right. `CSI ? 2031 h` subscribes, so the terminal can
    /// answer again *hours* later — a user switching their theme at dusk — and
    /// at that moment every coloured cell on the screen is wrong while nothing
    /// in the model has changed. The compositor diffs against what it believes
    /// it wrote, so a plain repaint request would compose the identical frame,
    /// find no difference and send nothing: the screen would keep the old
    /// palette until something else happened to touch each row. Only
    /// `Compositor::invalidate` is an honest answer.
    ///
    /// The second half is the cost of the first: the probe is asked once per
    /// attach and its two answers routinely land in one read, so an
    /// unconditional invalidate would be a full repaint on every keystroke that
    /// shared a buffer with one.
    #[test]
    fn a_second_appearance_report_repaints_every_coloured_cell() {
        // A whole project with a waiting agent in it, because a sidebar with no
        // project draws "no projects" and has no coloured cell to be wrong.
        let run = artm_core::RunId::from_parts(7, 1);
        let g = grid_with("shell", Size::new(60, 39));
        let (mut a, mut peer) =
            attached(vec![pane(0, None), pane(1, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::AgentList(vec![with_worktree(run, None)])).expect("say");
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(1)))).expect("say");
        a.set_spaces(&[snapshot(Vec::new()).summary]);
        let mut backend = NullBackend::new(SCREEN);
        pump(&mut a, &mut backend);
        pump(&mut a, &mut backend);

        // `step` paints before it absorbs, so an answer taken in one step
        // reaches the screen in the next.
        tap(&mut a, &mut backend, &[b"\x1b[?997;1n"]);
        pump(&mut a, &mut backend);
        assert_eq!(
            attention_colour(&a),
            crate::status::RowStatus::Awaiting.colour(artm_term::Appearance::Dark),
            "the terminal said dark and the row took the dark palette"
        );

        let frames = backend.frames;
        tap(&mut a, &mut backend, &[b"\x1b[?997;1n"]);
        pump(&mut a, &mut backend);
        assert_eq!(backend.frames, frames, "the same answer twice is not a repaint");

        // Dusk.
        tap(&mut a, &mut backend, &[b"\x1b[?997;2n"]);
        pump(&mut a, &mut backend);
        assert!(backend.frames > frames, "a changed answer must reach the terminal");
        assert_eq!(
            attention_colour(&a),
            crate::status::RowStatus::Awaiting.colour(artm_term::Appearance::Light),
            "and every cell of it, not only the ones something else happened to touch"
        );
    }

    // --------------------------------------------- `<CR>` enters what it is on

    /// `<CR>` was bound twice in normal mode — `mode.insert`, then
    /// `session.attach_selected` — and a `BTreeMap` keeps the last, so the
    /// first was dead from the day it was written. The product of that was a
    /// key that could attach to a project and could not enter a pane, which is
    /// the thing everybody tries first.
    #[test]
    fn enter_on_an_agent_focuses_its_pane_and_starts_typing() {
        let g = grid_with("$ ", Size::new(60, 39));
        let run = artm_core::RunId::from_parts(7, 1);
        let (mut a, mut peer) = attached(vec![pane(0, Some(run))], &[(pane_id(0), &g)]);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(0)))).expect("say");
        let mut backend = NullBackend::new(SCREEN);
        let _ = a.step(&mut Scripted::wire_only(), &mut backend).expect("step");

        a.tree.select_agent(run);
        a.bench.focus_role(PaneRole::Tree);
        a.action("tree.enter", 1).expect("the action must not fail");

        assert_eq!(a.bench.focus(), PaneRole::View, "the view is what the cursor was naming");
        assert_eq!(a.router.mode(), Mode::Insert, "and the next keystroke reaches it");
    }

    /// With the view already focused there is nowhere further in, so `<CR>` is
    /// the `mode.insert` the dead binding was reaching for.
    #[test]
    fn enter_in_the_view_is_the_way_back_to_typing() {
        let (mut a, _peer, _g) = plain_shell();
        a.bench.focus_role(PaneRole::View);
        a.router.set_mode(Mode::Normal);
        a.action("tree.enter", 1).expect("the action must not fail");
        assert_eq!(a.router.mode(), Mode::Insert);
        assert_eq!(a.bench.focus(), PaneRole::View, "and focus has not moved");
    }

    /// `<CR>` on the project already showing focuses its view, as on an agent
    /// row, and so starts typing as an agent row does: the first keystrokes
    /// after it used to be motions.
    #[test]
    fn enter_on_the_project_already_showing_starts_typing() {
        let (mut a, _peer, _g) = plain_shell();
        let session = a.session.expect("attached");
        a.bench.focus_role(PaneRole::Tree);
        a.router.set_mode(Mode::Normal);
        a.tree.select(crate::tree::Node::Project(session));
        a.action("tree.enter", 1).expect("the action must not fail");
        assert_eq!(a.bench.focus(), PaneRole::View);
        assert_eq!(a.router.mode(), Mode::Insert, "and the next keystroke is typing");
    }

    /// A group header is not a place. Focusing the view for it would leave the
    /// user typing into a pane they did not choose.
    #[test]
    fn enter_on_something_that_is_not_a_place_says_so() {
        let (mut a, _peer, _g) = plain_shell();
        a.bench.focus_role(PaneRole::Tree);
        a.router.set_mode(Mode::Normal);
        a.tree.select(crate::tree::Node::Elsewhere);
        a.action("tree.enter", 1).expect("the action must not fail");
        assert_eq!(a.router.mode(), Mode::Normal, "no mode change");
        assert_eq!(a.bench.focus(), PaneRole::Tree, "no focus change");
        assert!(
            a.note_text().to_owned().contains("nothing is selected"),
            "{}",
            a.note_text().to_owned()
        );
    }

    /// `<C-Space> h` into the sidebar leaves insert mode, so a bare `j` and `k`
    /// move the cursor there instead of being refused as typing.
    #[test]
    fn focusing_the_sidebar_from_insert_mode_switches_to_normal() {
        let (mut a, _peer, _g) = plain_shell();
        a.bench.focus_role(PaneRole::View);
        a.router.set_mode(Mode::Insert);
        a.action("pane.focus_left", 1).expect("the action must not fail");
        assert_eq!(a.bench.focus(), PaneRole::Tree, "the sidebar is left of the view");
        assert_eq!(a.router.mode(), Mode::Normal, "so j and k are the sidebar's keys");
    }

    /// Moving back out to the view does not change the mode: `i` or `<CR>`
    /// is still how typing starts, as it always was.
    #[test]
    fn focusing_the_view_from_the_sidebar_keeps_normal_mode() {
        let (mut a, _peer, _g) = plain_shell();
        a.bench.focus_role(PaneRole::Tree);
        a.router.set_mode(Mode::Normal);
        a.action("pane.focus_right", 1).expect("the action must not fail");
        assert_eq!(a.bench.focus(), PaneRole::View);
        assert_eq!(a.router.mode(), Mode::Normal);
    }

    /// `d` on the session's only shell used to earn a refusal that named `Q`
    /// and stopped: the daemon will not hold a session with no panes, so the
    /// close could not be served. A pointer is not an answer. `d` means "get
    /// rid of what this row stands for", and when the row is the project's only
    /// content, that is the project — so the question is the project's.
    #[test]
    fn d_on_the_only_shell_offers_to_end_the_project_it_is_the_whole_of() {
        let (mut a, _peer, _g) = plain_shell();
        in_sidebar(&mut a, crate::tree::Node::Terminal(pane_id(0)));
        a.action("tree.close", 1).expect("the action must not fail");

        let q = question(&a).expect("the only pane must ask, not refuse");
        assert!(q.contains("only pane"), "the question says why it is the project's: {q}");
        assert!(q.contains("ends the project"), "and what saying yes costs: {q}");
        assert!(
            !a.status_line().contains("Q kills the session"),
            "the dead-end sentence is gone: {}",
            a.status_line()
        );
    }

    /// The one place the dead-closes-without-a-question rule does not hold.
    /// The rule is about a consequence that matches its row; here an exited
    /// shell is cheap to lose and the project it is the last pane of is not.
    #[test]
    fn d_on_an_exited_only_shell_still_asks_because_the_project_goes_with_it() {
        let g = grid_with("$ ", Size::new(60, 39));
        let mut summary = pane(0, None);
        summary.exited = Some(0);
        let (mut a, _peer) = attached(vec![summary], &[(pane_id(0), &g)]);
        in_sidebar(&mut a, crate::tree::Node::Terminal(pane_id(0)));
        a.action("tree.close", 1).expect("the action must not fail");
        assert!(question(&a).is_some(), "an exited pane that is the project asks anyway");
    }

    /// Saying yes ends the project rather than sending a `Close` the daemon
    /// would refuse — the escalation is the whole point, so the message on the
    /// wire has to be the escalated one.
    #[test]
    fn saying_yes_to_the_only_shell_kills_the_session_and_not_the_pane() {
        let (mut a, mut peer, _g) = plain_shell();
        in_sidebar(&mut a, crate::tree::Node::Terminal(pane_id(0)));
        let _ = peer.received();
        a.action("tree.close", 1).expect("the action must not fail");
        a.overlay_key(artm_config::Key::char('y')).expect("yes");

        let sent = peer.received().expect("decode");
        assert!(
            sent.iter().any(|m| matches!(m, ClientMsg::KillSession { .. })),
            "the session is what ends: {sent:?}"
        );
        assert!(
            !sent
                .iter()
                .any(|m| matches!(m, ClientMsg::SetLayout { op: LayoutOp::Close { .. }, .. })),
            "and no Close is sent, because the daemon would refuse it: {sent:?}"
        );
    }

    /// The finding this answers: a user's whole project layer could be ignored
    /// with nothing on screen saying so. `artm config dump` was the only reader
    /// of `Loaded::warnings` in the client.
    #[test]
    fn a_configuration_warning_reaches_the_screen_and_not_just_the_log() {
        let cfg = config_warning(&[
            "ignoring untrusted project config /repo/.artm/config.toml; run `artm trust /repo` \
             to load it",
        ]);
        let (end, _peer) = loopback();
        let a = Attachment::new(
            Client::new(end, AnyCodec::default()),
            &cfg,
            SCREEN,
            TermCaps::minimal(),
        );

        assert!(
            a.note_text().contains("artm trust /repo"),
            "the recovery sentence is on screen: {}",
            a.note_text()
        );
        assert_eq!(a.events.notice_count(), 1, "and kept past the next keypress");
        assert!(
            a.events.notices().any(|n| n.contains("untrusted project config")),
            "in the overlay that means `things artm wants to tell you`"
        );
    }

    /// The note is a pointer, so it names the key that opens the overlay --
    /// read from the keymap, because a rebound leader must move it.
    #[test]
    fn the_note_counts_the_rest_and_names_the_key_that_shows_them() {
        let cfg = config_warning(&["first thing", "second thing", "third thing"]);
        let (end, _peer) = loopback();
        let a = Attachment::new(
            Client::new(end, AnyCodec::default()),
            &cfg,
            SCREEN,
            TermCaps::minimal(),
        );

        assert!(
            a.note_text().starts_with("first thing"),
            "the leading warning in full: {}",
            a.note_text()
        );
        assert!(a.note_text().contains("+2 more"), "the rest are counted: {}", a.note_text());
        let chord = cfg
            .keymap
            .chord_for(artm_config::Mode::Normal, "view.event_log")
            .expect("the default keymap binds the event log");
        assert!(
            a.note_text().contains(&chord.to_string()),
            "and the key is named: {}",
            a.note_text()
        );
        assert_eq!(a.events.notice_count(), 3, "all three are kept, not just the one shown");
    }

    /// The ordinary case must stay silent: a clean configuration is most
    /// configurations, and a client that always had something to say would
    /// teach the user to stop reading the status row.
    #[test]
    fn a_clean_configuration_says_nothing() {
        let cfg = config();
        assert!(cfg.warnings.is_empty(), "the fixture's defaults must load clean");
        let (end, _peer) = loopback();
        let a = Attachment::new(
            Client::new(end, AnyCodec::default()),
            &cfg,
            SCREEN,
            TermCaps::minimal(),
        );
        assert!(a.note_text().is_empty(), "nothing to say: {:?}", a.note_text());
        assert_eq!(a.events.notice_count(), 0);
    }

    /// A daemon from another build is said in full, kept in the event log,
    /// and stays on the status row after the toast has gone.
    #[test]
    fn a_daemon_from_another_build_is_said_and_stays_said() {
        let (end, _peer) = loopback();
        let mut a = Attachment::new(
            Client::new(end, AnyCodec::default()),
            &config(),
            SCREEN,
            TermCaps::minimal(),
        );
        let note = crate::build::mismatch_note("0.1.3+def4567", "0.1.3+abc1234", None);
        a.set_daemon_build(note.clone());
        let note = note.expect("a mismatch");
        assert_eq!(a.note_text(), note);
        assert!(a.events.notices().any(|n| n == note), "kept in the event log");

        a.expire_note(Instant::now() + NOTE_TTL);
        assert!(a.note_text().is_empty(), "the toast expires as every toast does");
        assert!(
            a.status_segments().iter().any(|s| s.text == crate::build::STATUS_SEGMENT),
            "the row keeps saying it"
        );
    }

    /// Matching builds, or a build that cannot say which it is, say nothing.
    #[test]
    fn the_same_build_says_nothing() {
        let (end, _peer) = loopback();
        let mut a = Attachment::new(
            Client::new(end, AnyCodec::default()),
            &config(),
            SCREEN,
            TermCaps::minimal(),
        );
        a.set_daemon_build(crate::build::mismatch_note("0.1.3+abc1234", "0.1.3+abc1234", None));
        a.set_daemon_build(crate::build::mismatch_note("0.1.3+unknown", "0.1.3+abc1234", None));
        assert!(a.note_text().is_empty());
        assert_eq!(a.events.notice_count(), 0);
        assert!(!a.status_segments().iter().any(|s| s.text == crate::build::STATUS_SEGMENT));
    }

    /// A note outlives its keystroke by [`NOTE_TTL`] and no longer.
    ///
    /// The regression this pins is a stale sentence reading as a current one:
    /// before the clock arrived, a note from ten minutes ago and a note from
    /// the key just pressed were the same two things on the same row.
    #[test]
    fn a_note_expires_and_the_row_stops_saying_it() {
        let (mut a, _peer) = attached(vec![pane(1, None)], &[]);
        a.note("something just happened");
        assert!(
            a.note_text().to_owned().contains("something just happened"),
            "the row says it at once: {}",
            a.note_text().to_owned()
        );

        // The clock, moved rather than waited on: a test that slept would be
        // five seconds of wall time and would still be a race.
        let (text, _) = a.note.take().expect("the note is set");
        a.note = Some((text, Instant::now() - NOTE_TTL - Duration::from_millis(1)));
        a.expire_note(Instant::now());

        assert!(a.note_text().is_empty(), "and stops: {:?}", a.note_text());
        assert!(
            !a.note_text().to_owned().contains("something just happened"),
            "the row stops saying it too: {}",
            a.note_text().to_owned()
        );
        assert!(a.needs_paint, "an expiry is a frame, or the row keeps the sentence until a key");
    }

    /// A live note asks the loop to wake for its own expiry, rather than
    /// relying on the idle tick to notice late.
    #[test]
    fn a_live_note_asks_to_be_woken_when_it_expires() {
        let (mut a, _peer) = attached(vec![pane(1, None)], &[]);
        a.wake.clear();
        a.note("still current");
        a.expire_note(Instant::now());
        let at = a.wake.deadline().expect("a live note wants a wake of its own");
        assert!(
            at.saturating_duration_since(Instant::now()) <= NOTE_TTL,
            "and wants it no later than its own expiry"
        );
    }

    /// A terminal below the layout's minimum draws the sentence saying so.
    ///
    /// The bug: the note was set and `paint` returned before `status_line` ran,
    /// so the explanation went to a frame that was never drawn and the user got
    /// a stale misaligned screen with no sign artm was alive. Reachable by
    /// dragging a window edge.
    #[test]
    fn a_terminal_too_small_is_told_so_on_the_screen() {
        let (mut a, _peer) = attached(vec![pane(1, None)], &[]);
        let mut backend = artm_term::NullBackend::default();

        let small = Size::new(40, 12);
        a.screen = small;
        a.painter.resize(small);
        a.painter.invalidate();
        backend.resize(small);
        a.needs_paint = true;
        a.paint(&mut backend).expect("a refusal to lay out is not a refusal to draw");

        let drawn: String = backend
            .ops
            .iter()
            .filter_map(|op| match op {
                artm_term::RenderOp::Cells(runs) => Some(runs),
                _ => None,
            })
            .flatten()
            .flat_map(|run| {
                std::iter::repeat_n(run.cell.text.as_char().unwrap_or(' '), usize::from(run.len))
            })
            .collect();
        assert!(
            drawn.contains("artm needs"),
            "the screen has to say it, not just the note: {drawn:?}"
        );
        assert!(drawn.contains("40x12"), "and name the size it actually is: {drawn:?}");
        assert!(
            a.note_text().contains("the layout needs at least"),
            "the long form survives for when the terminal grows back: {}",
            a.note_text()
        );
    }

    /// **README gap 2, closed.** A resize used to be noticed only by the 100 ms
    /// tick, so dragging a window edge gave continuous wrong-sized, wrapped,
    /// misaligned screen. The premise behind that -- that handling the signal
    /// would need `unsafe`, which this tree forbids outside `artm-pty` -- was
    /// true of `rustix::sigaction` and false of `signal_hook::flag::register`.
    ///
    /// What is testable here is the wiring, not the signal: raising a real
    /// `SIGWINCH` from a test would race the handler and could reach another
    /// test in the same process. So this asserts that a `Wake` carrying a
    /// resize is not idle, which is what stops the loop sleeping through one.
    #[test]
    fn a_resize_wake_is_not_an_idle_one() {
        assert!(Wake::default().is_idle(), "nothing happened");
        assert!(
            !Wake { resized: true, ..Wake::default() }.is_idle(),
            "a resize is an event, or the loop sleeps through the thing it has to redraw for"
        );
        assert!(!Wake { input: true, ..Wake::default() }.is_idle());
        assert!(!Wake { wire: true, ..Wake::default() }.is_idle());
    }

    // ------------------------------------------------ the status row's budget

    fn seg(priority: Priority, text: &str) -> Segment {
        Segment::new(priority, text)
    }

    /// **The regression this exists for.** The row was one flat `String` and
    /// the compositor clipped it at the right edge, so the *last* segments
    /// appended were the first lost -- and those were `"events were dropped"`,
    /// the half-typed chord, and the note, which is the client's only channel
    /// for what just happened. The tab list, which the screen shows anyway,
    /// survived them all.
    #[test]
    fn a_narrow_row_drops_the_facts_the_screen_already_shows_and_keeps_the_news() {
        let segments = vec![
            seg(Priority::Mode, "INSERT"),
            seg(Priority::Roster, "◐2 ●3"),
            seg(Priority::Session, "my-long-project-name"),
            seg(Priority::Tabs, "[1 2 3 4]"),
            seg(Priority::Hint, "<C-Space> ? keys"),
            seg(Priority::Lease, "view: typing goes here"),
            seg(Priority::Note, "pane 4 exited (1)"),
        ];
        let row = Segment::compose(&segments, 40);
        assert!(crate::paint::width_of(&row) <= 40, "within the budget: {row:?}");
        assert!(row.contains("pane 4 exited"), "the news survives: {row:?}");
        assert!(row.contains("INSERT"), "and the mode, which decides the next key: {row:?}");
        assert!(!row.contains("[1 2 3 4]"), "the tab ring goes first: {row:?}");
        assert!(row.ends_with('…'), "and a short row says it is short: {row:?}");
    }

    /// Where you are reads from the right edge, apart from what wants you,
    /// and when room runs out the standing facts on the right go first.
    #[test]
    fn the_right_zone_is_flush_right_and_yields_before_the_news() {
        let segments = vec![
            seg(Priority::Mode, "NORMAL").look(Look::Chip(artm_grid::Color::indexed(6))),
            seg(Priority::Note, "sent"),
            seg(Priority::Session, "webshop").on_right(),
        ];
        let row = Segment::compose_line(&segments, 40).text();
        assert_eq!(crate::paint::width_of(&row), 40, "the whole row: {row:?}");
        assert!(row.starts_with(" NORMAL  sent"), "a chip is padded and a space clear: {row:?}");
        assert!(row.ends_with("webshop"), "{row:?}");

        let row = Segment::compose(&segments, 16);
        assert!(!row.contains("webshop") && row.contains("sent"), "{row:?}");
    }

    /// Nothing is dropped when everything fits, and nothing is marked.
    #[test]
    fn a_wide_row_keeps_everything_in_its_composed_order() {
        let segments = vec![
            seg(Priority::Mode, "INSERT"),
            seg(Priority::Roster, "◐2 ●3"),
            seg(Priority::Session, "work"),
            seg(Priority::Note, "sent to run:7"),
        ];
        let row = Segment::compose(&segments, 120);
        assert_eq!(row, "INSERT · ◐2 ●3 · work · sent to run:7");
        assert!(!row.contains('…'), "nothing was dropped, so nothing says it was");
    }

    /// A user who has just pressed a key cares about nothing else that frame,
    /// and the mode indicator is two letters they can rediscover with `<Esc>`.
    #[test]
    fn a_note_that_fits_beside_nothing_gets_the_whole_row() {
        let segments = vec![
            seg(Priority::Mode, "INSERT"),
            seg(Priority::Roster, "◐2 ●3"),
            seg(Priority::Tabs, "[1 2 3 4 5 6]"),
            seg(Priority::Note, "the agents pane takes no typing; press l to focus the view"),
        ];
        let row = Segment::compose(&segments, 60);
        assert!(row.starts_with("the agents pane takes no typing"), "{row:?}");
        assert!(crate::paint::width_of(&row) <= 60, "{row:?}");
    }

    /// A sentence longer than the terminal is clipped rather than dropped: half
    /// a refusal beats none, and the clip marks itself.
    #[test]
    fn a_sentence_longer_than_the_terminal_is_clipped_not_lost() {
        let long = "nothing in a client's rows says which of them is a prompt: artm-shell marks \
                    prompts with OSC 133 and artm-grid keeps no record of them";
        let row = Segment::compose(&[seg(Priority::Note, long)], 40);
        assert!(crate::paint::width_of(&row) <= 40, "{row:?}");
        assert!(row.starts_with("nothing in a client's rows"), "the front survives: {row:?}");
        assert!(row.ends_with('…'), "{row:?}");
    }

    /// A one-column terminal is not a crash, and a zero-column one is not a
    /// panic. Both are reachable while a window is being dragged.
    #[test]
    fn an_absurdly_narrow_row_is_still_a_row() {
        let segments = vec![seg(Priority::Mode, "INSERT"), seg(Priority::Note, "hi")];
        for cols in 0..6usize {
            let row = Segment::compose(&segments, cols);
            assert!(
                crate::paint::width_of(&row) <= cols,
                "{cols} columns, got {row:?} ({} wide)",
                crate::paint::width_of(&row)
            );
        }
        assert_eq!(Segment::compose(&[], 80), "", "nothing to say is an empty row");
    }

    /// Priority is the inverse of durability, and the order is the whole
    /// design, so it is asserted rather than left to the enum's declaration.
    #[test]
    fn the_priority_order_puts_the_news_above_the_standing_facts() {
        let mut all = vec![
            Priority::Note,
            Priority::Tabs,
            Priority::Mode,
            Priority::Hint,
            Priority::Lagged,
            Priority::Session,
            Priority::Pending,
            Priority::Roster,
            Priority::Lease,
            Priority::Scrolled,
        ];
        all.sort();
        assert_eq!(
            all,
            vec![
                Priority::Hint,
                Priority::Session,
                Priority::Tabs,
                Priority::Lease,
                Priority::Scrolled,
                Priority::Roster,
                Priority::Mode,
                Priority::Lagged,
                Priority::Pending,
                Priority::Note,
            ],
            "cheapest first: the tab ring goes before the note, never the other way round"
        );
    }

    // ------------------------------------------------ the attention channel

    /// **The product's reason to exist, off-screen.** `[notify]` was fully
    /// specified in the schema, with considered defaults, and had no consumer
    /// anywhere in the workspace: a user configured it, watched `artm config
    /// dump` echo it back, and got silence for ever.
    #[test]
    fn a_run_that_starts_waiting_notifies_the_terminal_and_rings() {
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[]);
        let mut backend = artm_term::NullBackend::new(SCREEN);
        let run = artm_core::RunId::from_parts(0, 1);

        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(0))))
            .expect("the peer must send the transition");
        let mut driver = Scripted::wire_only();
        let _ = a.step(&mut driver, &mut backend).expect("step");

        assert_eq!(backend.notifications.len(), 1, "exactly one: {:?}", backend.notifications);
        let (title, body) = &backend.notifications[0];
        assert!(title.contains("awaiting_input"), "the title says what happened: {title:?}");
        assert!(body.contains("fix"), "and the body names the agent: {body:?}");
        assert_eq!(backend.bells, 1, "and the bell rings, for a user with notifications off");
    }

    /// A state nobody asked about is silent. The default `on` list is three
    /// states, not nine, and a client that notified on every transition would
    /// teach the user to turn notifications off.
    #[test]
    fn an_uninteresting_transition_notifies_nothing() {
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[]);
        let mut backend = artm_term::NullBackend::new(SCREEN);
        let run = artm_core::RunId::from_parts(0, 1);

        peer.say(&DaemonMsg::Events(vec![
            Event {
                seq: 1,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::Started {
                    run,
                    pane: pane_id(0),
                    label: Some("fix".to_owned()),
                    worktree: None,
                }),
            },
            Event {
                seq: 2,
                ts_ms: 0,
                payload: Payload::Run(RunEvent::StateChanged {
                    run,
                    from: TaskState::Starting,
                    to: TaskState::Working,
                    confidence: artm_core::Confidence::Certain,
                    urgency: artm_core::Urgency::Low,
                    reason: artm_proto::Reason::Starting,
                    duration_in_prev_ms: 10,
                }),
            },
        ]))
        .expect("say");
        let mut driver = Scripted::wire_only();
        let _ = a.step(&mut driver, &mut backend).expect("step");

        assert!(backend.notifications.is_empty(), "{:?}", backend.notifications);
        assert_eq!(backend.bells, 0, "and nothing rang");
    }

    /// `min_interval` is honoured, or the first busy minute teaches the user to
    /// turn the whole thing off. The **bell is not** rate-limited: it is one
    /// byte and a suppressed bell is a missed agent.
    #[test]
    fn a_second_notification_inside_the_interval_is_suppressed_but_still_rings() {
        let (mut a, mut peer) = attached(vec![pane(0, None)], &[]);
        let mut backend = artm_term::NullBackend::new(SCREEN);
        let mut driver = Scripted::wire_only();

        for (i, run) in [artm_core::RunId::from_parts(0, 1), artm_core::RunId::from_parts(0, 2)]
            .into_iter()
            .enumerate()
        {
            let seq = 1 + u64::try_from(i).unwrap_or(0) * 2;
            peer.say(&DaemonMsg::Events(waiting_events(seq, run, pane_id(0)))).expect("say");
            let _ = a.step(&mut driver, &mut backend).expect("step");
        }

        assert_eq!(
            backend.notifications.len(),
            1,
            "the default min_interval is ten seconds: {:?}",
            backend.notifications
        );
        assert_eq!(backend.bells, 2, "but both rang");
    }

    /// Nothing is sent where the user said to send nothing.
    #[test]
    fn protocol_none_sends_no_sequence() {
        let mut cfg = config();
        cfg.config.notify.protocol = artm_config::schema::NotifyProtocol::None;
        let (end, mut peer) = loopback();
        let mut client = Client::new(end, AnyCodec::default());
        client.offer(Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, Features::daemon_default(), true, false).expect("answer");
        client.settle().expect("settle");
        let mut a = Attachment::new(client, &cfg, SCREEN, TermCaps::minimal());

        let mut backend = artm_term::NullBackend::new(SCREEN);
        let run = artm_core::RunId::from_parts(0, 1);
        peer.say(&DaemonMsg::Events(waiting_events(1, run, pane_id(0)))).expect("say");
        let mut driver = Scripted::wire_only();
        let _ = a.step(&mut driver, &mut backend).expect("step");

        assert!(backend.notifications.is_empty(), "{:?}", backend.notifications);
        assert_eq!(backend.bells, 1, "the bell is a separate decision and stays on");
    }
}
