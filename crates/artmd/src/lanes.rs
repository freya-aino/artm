//! One client's outbound lanes: what may be dropped, what may not, and what
//! may never be more than one frame behind.
//!
//! This used to be a single `mpsc::channel` of 256 messages, and a channel is
//! the one thing a queue with two kinds of traffic in it cannot be: a full
//! channel forces one answer for a message whose cost of loss is a frame and
//! for a message whose cost of loss is the truth. The old code chose per
//! message at the send site — drop a delta, disconnect on a transition — which
//! was right as far as it went, and still had a delta waiting behind 255 other
//! messages.
//!
//! Two structures, three semantics — the shape is herdr's, read in
//! `src/server/client_transport.rs:299-320` and recorded in §3.1 of this
//! tree's review of it:
//!
//! - **The reliable lane** is a FIFO of everything that is not a frame. It is
//!   never grown past [`RELIABLE_BUDGET`] and a message in it is never dropped
//!   for being inconvenient: a client that cannot be told about a state change
//!   has a view that will be wrong indefinitely, so the overflow is a
//!   **disconnect**, said out loud, and the client reconnects and resyncs. The
//!   single exception is a payload `artm-proto` itself marks droppable — a
//!   metrics sample, a worktree status a later read supersedes — which is
//!   dropped at the lane rather than costing somebody their session over a
//!   number that is about to be replaced.
//! - **The render slot** holds at most **one** frame. A slow client therefore
//!   cannot build lag: the daemon sees the slot is occupied and coalesces into
//!   that client's own pending ops instead
//!   ([`crate::frames`]), which is cheaper than this queue could ever be and
//!   correct from the client's own baseline.
//! - **Order is preserved against the reliable lane by demotion.** A snapshot,
//!   an `Attached` with a new epoch, or a pane's raw passthrough bytes must not
//!   be overtaken by a frame computed before them, so pushing to the reliable
//!   lane while the slot is occupied *moves* the pending frame to the back of
//!   that lane first. It keeps its place; what it loses is the shortcut. That
//!   is herdr's fourth lane, which artm does not need as a lane: artm has no
//!   graphics channel, so the reliable lane **is** the ordered lane.
//!
//! A demoted frame still counts against [`Lanes::render_in_flight`], which is
//! what keeps "capacity one" true of the whole structure rather than of one
//! field in it. Demotion is a move and never an overflow: the frame was
//! accepted when it entered the slot, and the client's baseline has already
//! been advanced for it.

use std::collections::VecDeque;

use artm_proto::DaemonMsg;

/// How many bytes of reliable traffic the daemon will hold for one client
/// before it ends that client's connection.
///
/// **Why a number at all.** The requirement is that a stalled client must not
/// grow the daemon's memory, and this lane cannot drop, so the only remaining
/// bound is one that ends the connection.
///
/// **Why this number.** herdr buffers 64 MB here and the review says so; 64 MB
/// per client is a budget for a daemon that would rather hold a client's whole
/// session than let go of it. artm's reliable traffic is replies, event
/// batches, snapshots and demoted frames — a snapshot of a very large pane is
/// tens of KiB and a reply is hundreds of bytes — so 2 MiB is dozens of
/// snapshots or thousands of replies deep. A client further behind than that
/// is not slow, it is gone, and the honest thing is to say so: reattaching
/// costs one snapshot, while 64 MiB of it costs the machine. The budget is
/// also per client and the daemon serves several, which is the other half of
/// why the number is small.
pub const RELIABLE_BUDGET: usize = 2 * 1024 * 1024;

/// What pushing a message into a client's lanes did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// It is queued, and the socket task has been given something to do.
    Queued,
    /// The render slot was already occupied. The daemon asks before building a
    /// frame, so this is the answer to a question nobody should be asking —
    /// and the frame is *not* adopted as the client's baseline, which is the
    /// only thing that has to be true for it to be harmless.
    RenderBusy,
    /// The reliable lane is over budget and this message is droppable, so it
    /// was dropped. A later one supersedes it.
    Dropped,
    /// The reliable lane is over budget and this message is not droppable.
    /// The caller disconnects the client.
    Overflow,
}

/// The outbound side of one connection, as the loop sees it.
///
/// Held in an `Rc<RefCell<_>>` and shared with the connection task, which costs
/// nothing because [ADR-0033](../../SPEC.md#adr-0033--tokios-current-thread-scheduler-with-a-localset)
/// puts both on one thread. The task is woken through a separate one-slot
/// channel, so that dropping the loop's handle still ends the task the way a
/// closed channel used to.
#[derive(Debug)]
pub struct Lanes {
    reliable: VecDeque<(DaemonMsg, usize)>,
    reliable_bytes: usize,
    render: Option<DaemonMsg>,
    /// Frames accepted and not yet handed to the socket, wherever they are
    /// sitting. Never more than one.
    renders: usize,
    budget: usize,
}

impl Default for Lanes {
    fn default() -> Self {
        Self::new(RELIABLE_BUDGET)
    }
}

impl Lanes {
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self { reliable: VecDeque::new(), reliable_bytes: 0, render: None, renders: 0, budget }
    }

    /// Whether a frame is accepted but not yet written.
    ///
    /// The daemon reads this to decide whether to build a frame for this client
    /// at all; `true` means "coalesce, do not queue".
    #[must_use]
    pub const fn render_in_flight(&self) -> bool {
        self.renders > 0
    }

    /// Bytes of reliable traffic held for this client.
    #[must_use]
    pub const fn reliable_bytes(&self) -> usize {
        self.reliable_bytes
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reliable.is_empty() && self.render.is_none()
    }

    /// Queue one message.
    pub fn push(&mut self, msg: DaemonMsg) -> Push {
        if matches!(msg, DaemonMsg::FrameDelta { .. }) {
            if self.render_in_flight() {
                return Push::RenderBusy;
            }
            self.render = Some(msg);
            self.renders += 1;
            return Push::Queued;
        }
        // Anything else is ordered against frames, so a frame waiting in the
        // slot goes ahead of it rather than behind it.
        self.demote();
        let len = msg.approx_len();
        if self.reliable_bytes + len > self.budget {
            return if droppable(&msg) { Push::Dropped } else { Push::Overflow };
        }
        self.reliable_bytes += len;
        self.reliable.push_back((msg, len));
        Push::Queued
    }

    /// Move a pending frame into the reliable lane, keeping its place.
    fn demote(&mut self) {
        if let Some(frame) = self.render.take() {
            let len = frame.approx_len();
            // Deliberately not budgeted: this is a move of something already
            // accepted, and refusing it here would lose a frame the client's
            // baseline has already been advanced past.
            self.reliable_bytes += len;
            self.reliable.push_back((frame, len));
        }
    }

    /// The next message to write, reliable lane first.
    pub fn pop(&mut self) -> Option<DaemonMsg> {
        if let Some((msg, len)) = self.reliable.pop_front() {
            self.reliable_bytes -= len;
            if matches!(msg, DaemonMsg::FrameDelta { .. }) {
                self.renders = self.renders.saturating_sub(1);
            }
            return Some(msg);
        }
        let msg = self.render.take()?;
        self.renders = self.renders.saturating_sub(1);
        Some(msg)
    }
}

/// Whether the protocol itself says this message may be lost.
///
/// Only an event batch can be, and only if *every* payload in it can: one
/// transition in a coalesced batch makes the batch a transition, which is what
/// "state changes are never droppable" has to mean once events are coalesced.
/// Everything else in the reliable lane carries state, including raw
/// passthrough bytes — a byte stream has no snapshot that would repair a hole
/// in it, so a client that asked for one and cannot read it is disconnected
/// rather than quietly corrupted.
fn droppable(msg: &DaemonMsg) -> bool {
    match msg {
        DaemonMsg::Events(events) => events.iter().all(|e| e.payload.is_droppable()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key as _, RunId};
    use artm_grid::GridDelta;
    use artm_proto::{Event, Payload, Reason, RunEvent};

    fn pane() -> artm_core::PaneId {
        artm_core::PaneId::from_parts(0, 1)
    }

    fn frame() -> DaemonMsg {
        DaemonMsg::FrameDelta {
            epoch: 1,
            panes: vec![(pane(), GridDelta::default())],
            focus: pane(),
        }
    }

    fn reply() -> DaemonMsg {
        DaemonMsg::Pong { token: 1 }
    }

    fn event(payload: Payload) -> Event {
        Event { seq: 1, ts_ms: 0, payload }
    }

    /// The capacity-one rule, which is what stops a slow client building lag:
    /// the second frame is refused rather than queued, and the daemon coalesces
    /// instead.
    #[test]
    fn the_render_slot_holds_one_frame_and_refuses_the_next() {
        let mut l = Lanes::default();
        assert_eq!(l.push(frame()), Push::Queued);
        assert!(l.render_in_flight());
        assert_eq!(l.push(frame()), Push::RenderBusy);
        assert!(matches!(l.pop(), Some(DaemonMsg::FrameDelta { .. })));
        assert!(!l.render_in_flight(), "and the slot is free once it is written");
    }

    /// A snapshot that overtook the frame computed before it would hand the
    /// client a delta against a screen it had already replaced.
    #[test]
    fn a_reliable_message_demotes_a_pending_frame_rather_than_overtaking_it() {
        let mut l = Lanes::default();
        l.push(frame());
        l.push(reply());
        assert!(matches!(l.pop(), Some(DaemonMsg::FrameDelta { .. })), "the frame goes first");
        assert!(matches!(l.pop(), Some(DaemonMsg::Pong { .. })));
        assert!(l.is_empty());
    }

    /// Capacity one has to be a property of the whole structure: a demoted
    /// frame is still a frame in flight, or a client with chatty replies would
    /// accumulate one frame per reply.
    #[test]
    fn a_demoted_frame_still_counts_as_the_one_frame_in_flight() {
        let mut l = Lanes::default();
        l.push(frame());
        l.push(reply());
        assert!(l.render_in_flight(), "it moved; it did not leave");
        assert_eq!(l.push(frame()), Push::RenderBusy);
    }

    /// The reliable lane's whole point: it never drops what carries state, so
    /// the only bound left is the one that ends the connection.
    #[test]
    fn a_reliable_message_is_never_dropped_and_overflow_ends_the_connection() {
        let mut l = Lanes::new(4 * 1024);
        let mut pushed = 0;
        loop {
            match l.push(DaemonMsg::Error {
                code: artm_proto::ErrorCode::Internal,
                text: "x".repeat(200),
            }) {
                Push::Queued => pushed += 1,
                Push::Overflow => break,
                other => panic!("a state-carrying message must not be {other:?}"),
            }
            assert!(pushed < 1000, "the budget must bite");
        }
        assert!(pushed > 0);
        assert!(l.reliable_bytes() <= 4 * 1024, "and it was refused, not grown into");
    }

    /// The exception, and why it is one: a metrics sample that cannot be
    /// delivered is replaced by the next one, and disconnecting a client over
    /// it would be a worse answer than losing it.
    #[test]
    fn a_droppable_payload_is_dropped_at_the_lane_instead_of_ending_the_session() {
        let mut l = Lanes::new(256);
        let sample = DaemonMsg::Events(vec![Event {
            seq: 1,
            ts_ms: 0,
            payload: Payload::Run(RunEvent::Metrics {
                run: RunId::from_parts(0, 1),
                cpu_pct: 1.0,
                cpu_ewma: 1.0,
                rss_bytes: 2,
                children: 0,
                out_bytes: 0,
                idle_ms: 0,
            }),
        }]);
        while l.push(sample.clone()) == Push::Queued {}
        assert_eq!(l.push(sample), Push::Dropped);
    }

    #[test]
    fn nothing_in_this_lane_that_carries_state_is_droppable() {
        assert!(!droppable(&DaemonMsg::Detached));
        let transition = Payload::Run(RunEvent::StateChanged {
            run: RunId::from_parts(0, 1),
            from: artm_core::TaskState::Working,
            to: artm_core::TaskState::AwaitingInput,
            confidence: artm_core::Confidence::Certain,
            reason: Reason::ModelAsked,
            duration_in_prev_ms: 1,
            urgency: artm_core::Urgency::High,
        });
        assert!(!droppable(&DaemonMsg::Events(vec![event(transition)])));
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
        assert!(droppable(&DaemonMsg::Events(batch.clone())));

        let mut with_transition = batch;
        with_transition.push(event(Payload::Run(RunEvent::Finished {
            run: RunId::from_parts(0, 1),
            code: Some(0),
            signal: None,
            outcome: artm_core::OutcomeClass::Success,
            duration_ms: 1,
            worktree_dirty: false,
        })));
        assert!(!droppable(&DaemonMsg::Events(with_transition)));
    }
}
