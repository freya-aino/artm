//! Who gets an agent without asking, and how many at once.
//!
//! [ADR-0026] fills a project's agent pane when the project opens, and
//! [ADR-0040] makes the agents come back after a restart. Together those two
//! turn a quiet startup into a burst: *N* projects restored means *N* agents
//! spawned, each resolving a credential, each wanting a worktree, each wanting
//! a cgroup leaf. This module is the admission policy for that burst, and it is
//! a pure function of counters and a clock so it can be tested without
//! spawning anything.
//!
//! Three rules, all three from ADR-0040 and each with a failure it prevents:
//!
//! 1. **One agent per project, eagerly.** The second and later ones were
//!    explicit acts, so they come back as records rather than processes. Without
//!    this, a project someone once opened five agents in re-spawns five.
//! 2. **Rate-limited.** A restore is not a loop over the state file.
//! 3. **Backed off on failure.** A daemon that dies during restore must not
//!    crash-loop through every project on the machine — which is the failure
//!    that turns a bad configuration into a machine that will not settle.
//!
//! ## What this module deliberately does not decide
//!
//! Whether the spawn *succeeded*. An eager agent that cannot start must **not**
//! fail the thing that triggered it: a project opens whether or not its agent
//! does, the same way a dangling `defaults.harness` is a warning rather than a
//! refusal to load. A multiplexer that will not multiplex because an agent is
//! misconfigured has chosen the wrong thing to protect.
//!
//! [ADR-0026]: ../../artm/SPEC.md
//! [ADR-0040]: ../../../SPEC.md

use std::collections::BTreeMap;

use artm_core::SessionId;

/// How many eager spawns may be in flight or recently started at once.
///
/// Four rather than one because a restore of four projects should not take four
/// ticks, and rather than sixteen because each one is a process with a
/// credential and a worktree. The number is a guess with a reason, which is
/// better than a number without one — and it is one place, so measuring it
/// later changes one line.
pub const MAX_CONCURRENT_EAGER: usize = 4;

/// How long after a failed spawn before trying that project again.
///
/// Doubling, from this floor, to [`MAX_BACKOFF_MS`]. The floor is not zero
/// because the common failure is one that will still be true a millisecond
/// later — a missing binary, a repository that cannot provide a worktree.
pub const MIN_BACKOFF_MS: u64 = 2_000;

/// The ceiling on the doubling, so a project that failed all day is still
/// retried on the hour rather than never.
pub const MAX_BACKOFF_MS: u64 = 300_000;

/// Why an eager spawn was not attempted now.
///
/// Carried rather than collapsed into a `bool` because these reach a human in
/// different words: "not yet" is patience, "already has one" is correct, and
/// "backing off" is the one that wants the cause named beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deferred {
    /// This project already has an agent. Not a failure: the rule.
    AlreadyHasAgent,
    /// Too many spawns in flight. Try on a later tick.
    AtConcurrencyLimit,
    /// This project's last spawn failed and its backoff has not elapsed.
    BackingOff { until_ms: u64 },
    /// Nothing names a harness to spawn, or the name dangles.
    NoDefaultHarness,
}

/// The eager-spawn admission policy.
///
/// Holds counters and per-project backoff, nothing else — no config, no
/// registry, no spawning. A caller asks [`Self::admit`], and tells it what
/// happened with [`Self::succeeded`] or [`Self::failed`].
#[derive(Debug, Default)]
pub struct EagerPolicy {
    in_flight: usize,
    /// Per project: when it may next be tried, and how long the last wait was.
    backoff: BTreeMap<SessionId, Backoff>,
}

#[derive(Debug, Clone, Copy)]
struct Backoff {
    until_ms: u64,
    last_ms: u64,
}

impl EagerPolicy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether to spawn an eager agent for this project right now.
    ///
    /// `has_agent` is the one-per-project rule's input and the caller owns it,
    /// because this module does not know what an agent is — only how many of
    /// them it is allowed to start.
    pub fn admit(
        &mut self,
        session: SessionId,
        has_agent: bool,
        has_default_harness: bool,
        now_ms: u64,
    ) -> Result<Admitted, Deferred> {
        if has_agent {
            return Err(Deferred::AlreadyHasAgent);
        }
        if !has_default_harness {
            return Err(Deferred::NoDefaultHarness);
        }
        if let Some(b) = self.backoff.get(&session)
            && now_ms < b.until_ms
        {
            return Err(Deferred::BackingOff { until_ms: b.until_ms });
        }
        if self.in_flight >= MAX_CONCURRENT_EAGER {
            return Err(Deferred::AtConcurrencyLimit);
        }
        self.in_flight += 1;
        Ok(Admitted { session })
    }

    /// The spawn worked. Clears the project's backoff.
    pub fn succeeded(&mut self, admitted: Admitted) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.backoff.remove(&admitted.session);
    }

    /// The spawn failed. Doubles this project's wait, from
    /// [`MIN_BACKOFF_MS`] and capped at [`MAX_BACKOFF_MS`].
    pub fn failed(&mut self, admitted: Admitted, now_ms: u64) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let next = self.backoff.get(&admitted.session).map_or(MIN_BACKOFF_MS, |b| {
            b.last_ms.saturating_mul(2).clamp(MIN_BACKOFF_MS, MAX_BACKOFF_MS)
        });
        self.backoff.insert(
            admitted.session,
            Backoff { until_ms: now_ms.saturating_add(next), last_ms: next },
        );
    }

    /// Forget a project, because its session is gone.
    ///
    /// Without this the map grows with every session the daemon has ever
    /// failed to fill, which is a leak with a long fuse: ids are never reused,
    /// so nothing would ever collide and nothing would ever be cleaned.
    pub fn forget(&mut self, session: SessionId) {
        self.backoff.remove(&session);
    }

    #[must_use]
    pub const fn in_flight(&self) -> usize {
        self.in_flight
    }

    #[must_use]
    pub fn is_backing_off(&self, session: SessionId, now_ms: u64) -> bool {
        self.backoff.get(&session).is_some_and(|b| now_ms < b.until_ms)
    }
}

/// Permission to spawn one eager agent, which must be handed back.
///
/// Not `Copy`, and carries the session, so a caller cannot report the outcome
/// of a spawn it was not admitted for, and cannot forget to report one without
/// the slot staying taken. That is the whole reason this is a type rather than
/// a `bool`: the concurrency count is only correct if every admission is
/// resolved exactly once.
#[derive(Debug, PartialEq, Eq)]
pub struct Admitted {
    session: SessionId,
}

impl Admitted {
    #[must_use]
    pub const fn session(&self) -> SessionId {
        self.session
    }
}

#[cfg(test)]
mod tests {
    use artm_core::Key;

    use super::*;

    fn s(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    /// Rule 1. The second agent in a project was an explicit act and does not
    /// come back as a process.
    #[test]
    fn a_project_that_already_has_an_agent_gets_no_eager_one() {
        let mut p = EagerPolicy::new();
        assert_eq!(p.admit(s(1), true, true, 0), Err(Deferred::AlreadyHasAgent));
        assert_eq!(p.in_flight(), 0, "a refusal takes no slot");
    }

    #[test]
    fn nothing_is_spawned_when_no_harness_is_named() {
        let mut p = EagerPolicy::new();
        assert_eq!(p.admit(s(1), false, false, 0), Err(Deferred::NoDefaultHarness));
    }

    /// Rule 2. A restore is not a loop over the state file.
    #[test]
    fn restoring_many_projects_admits_only_the_concurrency_limit() {
        let mut p = EagerPolicy::new();
        let mut admitted = Vec::new();
        for i in 0..20 {
            match p.admit(s(i), false, true, 0) {
                Ok(a) => admitted.push(a),
                Err(e) => assert_eq!(e, Deferred::AtConcurrencyLimit, "session {i}"),
            }
        }
        assert_eq!(admitted.len(), MAX_CONCURRENT_EAGER);
        assert_eq!(p.in_flight(), MAX_CONCURRENT_EAGER);
    }

    #[test]
    fn a_resolved_spawn_frees_its_slot_for_the_next_project() {
        let mut p = EagerPolicy::new();
        let a = p.admit(s(1), false, true, 0).expect("first");
        assert_eq!(p.in_flight(), 1);
        p.succeeded(a);
        assert_eq!(p.in_flight(), 0, "the slot comes back");
        assert!(p.admit(s(2), false, true, 0).is_ok());
    }

    /// Rule 3, and the failure it exists for: a daemon that dies during restore
    /// must not crash-loop through every project on the machine.
    #[test]
    fn a_failed_spawn_backs_off_before_the_project_is_tried_again() {
        let mut p = EagerPolicy::new();
        let a = p.admit(s(1), false, true, 0).expect("admitted");
        p.failed(a, 0);

        assert_eq!(
            p.admit(s(1), false, true, 0),
            Err(Deferred::BackingOff { until_ms: MIN_BACKOFF_MS }),
            "immediately retried is exactly the crash-loop"
        );
        assert!(p.admit(s(1), false, true, MIN_BACKOFF_MS).is_ok(), "and then it may try again");
    }

    #[test]
    fn repeated_failures_double_the_wait_up_to_the_ceiling() {
        let mut p = EagerPolicy::new();
        let mut now = 0;
        let mut waits = Vec::new();
        for _ in 0..12 {
            let a = p.admit(s(1), false, true, now).expect("admitted");
            p.failed(a, now);
            let Err(Deferred::BackingOff { until_ms }) = p.admit(s(1), false, true, now) else {
                panic!("should be backing off");
            };
            waits.push(until_ms - now);
            now = until_ms;
        }
        assert_eq!(waits[0], MIN_BACKOFF_MS);
        assert_eq!(waits[1], MIN_BACKOFF_MS * 2);
        assert_eq!(waits[2], MIN_BACKOFF_MS * 4);
        assert_eq!(*waits.last().expect("waits"), MAX_BACKOFF_MS, "capped, not unbounded");
        assert!(waits.windows(2).all(|w| w[1] >= w[0]), "monotonic");
    }

    /// A project that starts working again should not keep its penalty.
    #[test]
    fn a_success_after_a_failure_clears_the_backoff() {
        let mut p = EagerPolicy::new();
        let a = p.admit(s(1), false, true, 0).expect("admitted");
        p.failed(a, 0);
        assert!(p.is_backing_off(s(1), 0));

        let a = p.admit(s(1), false, true, MIN_BACKOFF_MS).expect("past the wait");
        p.succeeded(a);
        assert!(!p.is_backing_off(s(1), MIN_BACKOFF_MS), "the penalty is not sticky");

        let a = p.admit(s(1), false, true, MIN_BACKOFF_MS).expect("admitted");
        p.failed(a, MIN_BACKOFF_MS);
        let Err(Deferred::BackingOff { until_ms }) = p.admit(s(1), false, true, MIN_BACKOFF_MS)
        else {
            panic!("backing off");
        };
        assert_eq!(
            until_ms - MIN_BACKOFF_MS,
            MIN_BACKOFF_MS,
            "and the next failure starts from the floor again, not from where it left off"
        );
    }

    /// One project backing off must not hold up the others, which is the whole
    /// point of keying the backoff per project rather than globally.
    #[test]
    fn one_project_backing_off_does_not_stop_another_starting() {
        let mut p = EagerPolicy::new();
        let a = p.admit(s(1), false, true, 0).expect("admitted");
        p.failed(a, 0);
        assert!(p.is_backing_off(s(1), 0));
        assert!(p.admit(s(2), false, true, 0).is_ok(), "a different project is unaffected");
    }

    /// Ids are never reused, so nothing would ever collide and nothing would
    /// ever be cleaned.
    #[test]
    fn forgetting_a_closed_session_keeps_the_backoff_map_from_growing_forever() {
        let mut p = EagerPolicy::new();
        for i in 0..50 {
            let a = p.admit(s(i), false, true, 0).expect("admitted");
            p.failed(a, 0);
            p.forget(s(i));
        }
        assert!(!p.is_backing_off(s(0), 0));
        assert!(!p.is_backing_off(s(49), 0));
    }

    /// The concurrency count is only correct if every admission is resolved
    /// exactly once, which is why `Admitted` is a value that must be handed
    /// back rather than a `bool`.
    #[test]
    fn an_admission_names_the_project_it_was_granted_for() {
        let mut p = EagerPolicy::new();
        let a = p.admit(s(7), false, true, 0).expect("admitted");
        assert_eq!(a.session(), s(7));
    }
}
