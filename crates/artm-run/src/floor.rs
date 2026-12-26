//! The floor queue: which runs get to take a turn, and what happens when the
//! provider says no.
//!
//! The name came from this crate's manifest before the thing existed — *"the
//! agent run: its turn loop, its state machine, and the floor queue"* — so the
//! first job was to decide what it is. It is **the admission queue for turn
//! slots**, and ADR-0027 in `SPEC.md` argues the shape. The short version:
//!
//! - A turn is three expensive things at once: a model call, a pty with a
//!   framed bash in it, and a sandbox. `run.max_concurrent` (default 4) caps
//!   how many runs hold one of those at a time; the rest wait.
//! - Waiting is **FIFO, and a run that has just taken a turn goes to the
//!   back**. Not a priority queue: the obvious priority — "whoever is closest
//!   to finishing" — is unknowable, and every approximation of it starves the
//!   run that needs the most turns, which is the run most likely to be the one
//!   that matters. Round-robin is the only discipline that can be argued for
//!   without pretending to know something.
//! - A provider rate limit is **shared, so the back-off is too.** Six runs
//!   against one organisation's quota do not each have their own 429. When one
//!   run's turn comes back rate-limited, the whole floor holds until the
//!   server's own `retry-after` has passed, rather than five more runs each
//!   discovering the same limit and each paying a retry for it. That is the same
//!   thundering-herd argument `artm-provider`'s jittered backoff makes one layer
//!   down, and it is the one piece of cross-run state that genuinely has to
//!   live above a single run.
//! - A **spend cap is not a rate limit.** A 429 carrying
//!   `enforced_spend_limit_reached` cannot succeed until a human raises a limit,
//!   so it does not produce a cooldown: it **closes the floor**, with a reason,
//!   and no run is admitted until somebody reopens it. `artm-provider` already
//!   distinguishes the two and refuses rather than retrying
//!   (`a_spend_cap_rate_limit_is_refused_rather_than_retried`); this is the same
//!   decision at run scope.
//!
//! Everything here is a **pure data structure with no clock of its own**: the
//! caller passes `now`. That is what makes the fairness and cooldown rules
//! testable in microseconds, and it is the same discipline as
//! `artm-shell`'s core and `artm-sandbox`'s rails.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use artm_core::RunId;
use artm_provider::{Refusal, RefusalKind};

/// Why a run was not admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    /// Every slot is held. `ahead` is how many runs are queued in front.
    Queued { ahead: usize, slots: usize },
    /// The provider rate-limited somebody, and the floor is honouring it.
    RateLimited { until: Instant },
    /// The floor is shut. Nothing runs until it is reopened.
    Closed { reason: String },
    /// This run already holds a slot.
    AlreadyRunning,
}

impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued { ahead, slots } => write!(
                f,
                "waiting for one of {slots} turn slots, with {ahead} run(s) ahead \
                 (run.max_concurrent)"
            ),
            Self::RateLimited { .. } => f.write_str(
                "the provider rate-limited this organisation, so the whole floor is holding \
                 rather than each run discovering the same limit",
            ),
            Self::Closed { reason } => write!(f, "the floor is closed: {reason}"),
            Self::AlreadyRunning => f.write_str("this run already holds a turn slot"),
        }
    }
}

/// The admission queue for turn slots.
#[derive(Debug, Clone)]
pub struct FloorQueue {
    slots: usize,
    holding: Vec<RunId>,
    waiting: VecDeque<RunId>,
    cooldown: Option<Instant>,
    closed: Option<String>,
}

impl Default for FloorQueue {
    fn default() -> Self {
        Self::new(artm_config::schema::RunConfig::default().max_concurrent)
    }
}

impl FloorQueue {
    /// A floor with `slots` turn slots.
    ///
    /// A zero is clamped to one rather than refused: `run.max_concurrent = 0`
    /// is already fatal in `artm-config`'s own validation, and a queue that can
    /// never admit anything is a deadlock dressed as a configuration.
    #[must_use]
    pub fn new(slots: usize) -> Self {
        Self {
            slots: slots.max(1),
            holding: Vec::new(),
            waiting: VecDeque::new(),
            cooldown: None,
            closed: None,
        }
    }

    #[must_use]
    pub const fn slots(&self) -> usize {
        self.slots
    }

    #[must_use]
    pub fn running(&self) -> &[RunId] {
        &self.holding
    }

    #[must_use]
    pub fn queued(&self) -> usize {
        self.waiting.len()
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.is_some()
    }

    /// Why the floor is closed, if it is.
    #[must_use]
    pub fn closed_reason(&self) -> Option<&str> {
        self.closed.as_deref()
    }

    /// When the shared cooldown expires, if one is in force.
    #[must_use]
    pub fn cooling_until(&self) -> Option<Instant> {
        self.cooldown
    }

    /// Ask for a turn slot.
    ///
    /// Joining the queue is idempotent: a run that asks twice is queued once,
    /// which matters because the daemon's event loop will call this on every
    /// wakeup and a run must never appear twice in the same queue.
    pub fn admit(&mut self, run: RunId, now: Instant) -> std::result::Result<(), Wait> {
        if let Some(reason) = self.closed.clone() {
            self.enqueue(run);
            return Err(Wait::Closed { reason });
        }
        if self.holding.contains(&run) {
            return Err(Wait::AlreadyRunning);
        }
        if let Some(until) = self.cooldown {
            if now < until {
                self.enqueue(run);
                return Err(Wait::RateLimited { until });
            }
            self.cooldown = None;
        }
        if self.holding.len() >= self.slots {
            self.enqueue(run);
            let ahead = self
                .waiting
                .iter()
                .position(|r| *r == run)
                .unwrap_or_else(|| self.waiting.len().saturating_sub(1));
            return Err(Wait::Queued { ahead, slots: self.slots });
        }
        // Admitting out of turn would make the queue decorative, so a run at
        // the front of the queue is served even when the asker is somebody
        // else. The asker is told how many are ahead of it.
        if let Some(front) = self.waiting.front().copied()
            && front != run
        {
            self.enqueue(run);
            let ahead = self.waiting.iter().position(|r| *r == run).unwrap_or(0);
            return Err(Wait::Queued { ahead, slots: self.slots });
        }
        self.waiting.retain(|r| *r != run);
        self.holding.push(run);
        Ok(())
    }

    /// Give the slot back.
    ///
    /// The run is **not** queued again here. It joins the back of the queue
    /// the next time it actually asks, which is the whole fairness rule — a
    /// run that just took a turn has had its go — without the failure the
    /// eager version had: a run released into the queue that then never asked
    /// again (suspended on a question, finished) sat at the front, and since
    /// only the front is served, it held every other run out.
    pub fn release(&mut self, run: RunId) {
        self.holding.retain(|r| *r != run);
    }

    /// The run is over. It holds nothing and waits for nothing.
    pub fn retire(&mut self, run: RunId) {
        self.holding.retain(|r| *r != run);
        self.waiting.retain(|r| *r != run);
    }

    /// Hold the whole floor for `after`, because the provider said so.
    ///
    /// Takes the longest of any outstanding cooldown and this one: two runs
    /// hitting the same limit should not shorten the wait.
    pub fn cool_down(&mut self, after: Duration, now: Instant) {
        let until = now + after;
        self.cooldown = Some(self.cooldown.map_or(until, |c| c.max(until)));
        tracing::info!(secs = after.as_secs(), "the floor is holding for a provider rate limit");
    }

    /// Shut the floor. Nothing is admitted until [`Self::reopen`].
    pub fn close(&mut self, reason: impl std::fmt::Display) {
        let reason = reason.to_string();
        tracing::warn!(%reason, "the floor is closed");
        self.closed = Some(reason);
    }

    /// Open it again, after a human has done whatever the reason asked for.
    pub fn reopen(&mut self) {
        self.closed = None;
        self.cooldown = None;
    }

    /// Apply a provider refusal to the floor.
    ///
    /// This is the function the run loop calls with whatever came back, and the
    /// distinction it draws is the one that matters: a transient rate limit
    /// becomes a shared cooldown, a spend cap closes the floor, and everything
    /// else is one run's problem and changes nothing here.
    ///
    /// `retry_after` is the server's own header, which `artm-provider`'s rails
    /// have already capped. `None` falls back to `default_cooldown`, because a
    /// rate limit with no header still should not be retried instantly.
    pub fn apply_refusal(
        &mut self,
        refusal: &Refusal,
        retry_after: Option<Duration>,
        default_cooldown: Duration,
        now: Instant,
    ) -> FloorEffect {
        match &refusal.kind {
            RefusalKind::Transport { attempts } if refusal.retryable => {
                self.cool_down(retry_after.unwrap_or(default_cooldown), now);
                FloorEffect::CooledDown { attempts: *attempts }
            }
            // A spend cap is true of every run at once and only a human can
            // clear it: retrying cannot succeed, and letting five more runs
            // each find that out costs five more calls. It is its own kind so
            // that this is the *only* refusal that closes the floor -- a
            // permanent transport failure (an unexpected 4xx) is one run's.
            RefusalKind::SpendCapReached => {
                self.close(&refusal.reason);
                FloorEffect::Closed
            }
            _ => FloorEffect::Nothing,
        }
    }

    fn enqueue(&mut self, run: RunId) {
        if !self.waiting.contains(&run) {
            self.waiting.push_back(run);
        }
    }
}

/// What a refusal did to the floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorEffect {
    /// Nothing: one run's refusal, one run's problem.
    Nothing,
    /// The whole floor is holding.
    CooledDown { attempts: u32 },
    /// The floor is shut until a human acts.
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    fn id(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    #[test]
    fn the_default_floor_runs_four_turns_at_once() {
        assert_eq!(FloorQueue::default().slots(), 4);
    }

    #[test]
    fn a_zero_slot_floor_is_clamped_rather_than_deadlocked() {
        let mut f = FloorQueue::new(0);
        assert_eq!(f.slots(), 1);
        f.admit(id(1), Instant::now()).expect("one slot is still a slot");
    }

    #[test]
    fn the_slot_count_is_the_cap_and_the_rest_queue_in_arrival_order() {
        let now = Instant::now();
        let mut f = FloorQueue::new(2);
        f.admit(id(1), now).expect("slot 1");
        f.admit(id(2), now).expect("slot 2");
        let w = f.admit(id(3), now).expect_err("the floor is full");
        assert_eq!(w, Wait::Queued { ahead: 0, slots: 2 });
        let w = f.admit(id(4), now).expect_err("still full");
        assert_eq!(w, Wait::Queued { ahead: 1, slots: 2 }, "arrival order");
        assert_eq!(f.running().len(), 2);
        assert_eq!(f.queued(), 2);
    }

    #[test]
    fn a_run_never_holds_two_slots_however_often_it_asks() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        f.admit(id(1), now).expect("admitted");
        assert_eq!(f.admit(id(1), now), Err(Wait::AlreadyRunning));
        assert_eq!(f.running(), [id(1)]);
    }

    #[test]
    fn asking_twice_while_queued_does_not_queue_twice() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        f.admit(id(1), now).expect("admitted");
        f.admit(id(2), now).expect_err("full");
        f.admit(id(2), now).expect_err("still full");
        assert_eq!(f.queued(), 1, "the daemon asks on every wakeup");
    }

    /// The fairness rule, and the reason release does not simply free a slot.
    #[test]
    fn a_run_that_just_took_a_turn_goes_to_the_back_of_the_queue() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        f.admit(id(1), now).expect("admitted");
        f.admit(id(2), now).expect_err("queued");
        f.release(id(1));
        // Run 1 asking again must not jump run 2, which has been waiting.
        let w = f.admit(id(1), now).expect_err("run 2 is ahead");
        assert!(matches!(w, Wait::Queued { .. }), "{w:?}");
        f.admit(id(2), now).expect("the run that waited goes first");
        assert_eq!(f.running(), [id(2)]);
    }

    #[test]
    fn two_runs_sharing_one_slot_alternate_rather_than_starving_one_of_them() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        let mut served = Vec::new();
        f.admit(id(1), now).expect("first");
        f.admit(id(2), now).expect_err("queued behind it");
        served.push(id(1));
        for _ in 0..5 {
            let holder = f.running()[0];
            f.release(holder);
            // Both ask, every round, as the daemon's loop would.
            let a = f.admit(id(1), now);
            let b = f.admit(id(2), now);
            assert!(a.is_ok() || b.is_ok(), "somebody must get the slot");
            served.push(f.running()[0]);
        }
        assert_eq!(served, [id(1), id(2), id(1), id(2), id(1), id(2)]);
    }

    #[test]
    fn a_retired_run_holds_nothing_and_waits_for_nothing() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        f.admit(id(1), now).expect("admitted");
        f.admit(id(2), now).expect_err("queued");
        f.retire(id(1));
        f.retire(id(2));
        assert_eq!(f.queued(), 0);
        assert!(f.running().is_empty());
    }

    /// The one piece of cross-run state that genuinely belongs above a run.
    #[test]
    fn a_rate_limit_holds_the_whole_floor_not_just_the_run_that_hit_it() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        let refusal =
            Refusal::transient(RefusalKind::Transport { attempts: 3 }, "429 rate_limit_error");
        let effect =
            f.apply_refusal(&refusal, Some(Duration::from_secs(30)), Duration::from_secs(5), now);
        assert_eq!(effect, FloorEffect::CooledDown { attempts: 3 });

        for n in 1..=4 {
            let w = f.admit(id(n), now).expect_err("the floor is holding");
            assert!(matches!(w, Wait::RateLimited { .. }), "{w:?}");
        }
        // And it lifts on its own, in arrival order.
        let later = now + Duration::from_secs(31);
        f.admit(id(1), later).expect("the cooldown expired");
        assert_eq!(f.cooling_until(), None);
    }

    #[test]
    fn the_longest_outstanding_cooldown_wins_so_a_second_run_cannot_shorten_the_wait() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        f.cool_down(Duration::from_secs(60), now);
        f.cool_down(Duration::from_secs(5), now);
        let until = f.cooling_until().expect("still cooling");
        assert!(until >= now + Duration::from_secs(60));
    }

    #[test]
    fn a_rate_limit_with_no_retry_after_header_still_does_not_retry_instantly() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        let refusal = Refusal::transient(RefusalKind::Transport { attempts: 1 }, "529");
        f.apply_refusal(&refusal, None, Duration::from_secs(5), now);
        assert!(f.cooling_until().is_some());
        assert!(f.admit(id(1), now).is_err());
        f.admit(id(1), now + Duration::from_secs(6)).expect("five seconds later");
    }

    /// A spend cap is not a rate limit: no amount of waiting fixes it.
    #[test]
    fn a_spend_cap_closes_the_floor_rather_than_cooling_it_down() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        let refusal = Refusal::permanent(
            RefusalKind::SpendCapReached,
            "the organisation's spend limit has been reached; a human must raise it",
        );
        assert_eq!(
            f.apply_refusal(&refusal, None, Duration::from_secs(5), now),
            FloorEffect::Closed
        );
        assert!(f.is_closed());
        assert!(f.closed_reason().expect("a reason").contains("spend limit"));

        let w =
            f.admit(id(1), now + Duration::from_secs(3600)).expect_err("an hour changes nothing");
        assert!(matches!(w, Wait::Closed { .. }), "{w:?}");

        f.reopen();
        f.admit(id(1), now).expect("a human raised the limit");
    }

    #[test]
    fn a_refusal_that_is_not_about_the_service_leaves_the_floor_alone() {
        let now = Instant::now();
        let mut f = FloorQueue::new(4);
        for kind in [
            RefusalKind::NoDecision,
            RefusalKind::Ambiguous { calls: 2 },
            RefusalKind::OutputTruncated { max_tokens: 32_000 },
            RefusalKind::PolicyDecline { category: None },
            // A permanent transport failure -- an unexpected 4xx -- is not a
            // spend cap, and closing the floor for every run on it was wrong.
            RefusalKind::Transport { attempts: 1 },
        ] {
            let r = Refusal::permanent(kind, "one run's problem");
            assert_eq!(
                f.apply_refusal(&r, None, Duration::from_secs(5), now),
                FloorEffect::Nothing
            );
        }
        assert!(!f.is_closed());
        assert_eq!(f.cooling_until(), None);
        f.admit(id(1), now).expect("the floor never noticed");
    }

    /// A released run is not queued again until it asks. The eager version
    /// left a run that never asked again at the front, and only the front is
    /// served, so everyone behind it waited for ever.
    #[test]
    fn a_released_run_that_never_asks_again_does_not_block_the_queue() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        f.admit(id(1), now).expect("slot");
        f.release(id(1));
        assert_eq!(f.queued(), 0, "release queues nothing");
        // Run 1 is now waiting on a person and does not ask. Run 2 must get in.
        f.admit(id(2), now).expect("nothing ahead of it");
    }

    /// Fairness still holds: a run that asks again after its turn goes behind
    /// one that was already waiting.
    #[test]
    fn a_run_that_asks_again_goes_behind_the_ones_already_waiting() {
        let now = Instant::now();
        let mut f = FloorQueue::new(1);
        f.admit(id(1), now).expect("slot");
        assert!(f.admit(id(2), now).is_err(), "2 waits");
        f.release(id(1));
        let w = f.admit(id(1), now).expect_err("2 was first");
        assert!(matches!(w, Wait::Queued { ahead: 1, .. }), "{w:?}");
        f.admit(id(2), now).expect("2's turn");
    }

    #[test]
    fn every_wait_explains_itself_in_a_sentence_a_user_can_act_on() {
        let waits = [
            Wait::Queued { ahead: 2, slots: 4 },
            Wait::RateLimited { until: Instant::now() },
            Wait::Closed { reason: "spend cap".into() },
            Wait::AlreadyRunning,
        ];
        for w in waits {
            let text = w.to_string();
            assert!(text.len() > 20, "{text}");
        }
    }
}
