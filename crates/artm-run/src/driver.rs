//! [`ShellSide`] over `artm-shell`'s async driver. Behind the `tokio` feature.
//!
//! The only module in this crate that needs a reactor, and it does nothing but
//! turn a dispatch plus a stream of [`ShellEvent`]s into one awaited
//! [`TurnOutcome`]. Every decision it appears to make came out of
//! `AgentShell`: it dispatches through the core, steps the driver until the
//! core says the turn ended, and hands back what the core said.
//!
//! Two things it does own, because nothing below it can.
//!
//! **The turn deadline.** `AgentShell` bounds a command only by `async_after`,
//! which *detaches* rather than interrupts, so `shell.turn_deadline` has no
//! field anywhere in `artm-shell`. This module races the step loop against the
//! deadline and calls `AgentShell::interrupt_up_to` when it expires. The
//! first rung is `Int` — `^C`, what a person would press, and the one a program
//! can clean up after — and `AgentShell::on_deadline` escalates from there one
//! rung per `interrupt_step`, stopping at the configured ceiling: a user who set
//! `interrupt_max = "int"` asked for the ladder to stop at `^C`. A deadline
//! that fires just as the command ends finds the shell already back in the
//! foreground; that is a finished turn, and the end record is read as usual.
//!
//! **Nothing here requires `Send`.** The supervisor arrives as a per-call
//! `&mut dyn`, exactly as `ShellDriver` takes it, so one `spawn_local` task per
//! run is all the daemon needs and the no-locking invariant is never put under
//! pressure.

use std::time::{Duration, Instant};

use artm_core::{Error, Result};
use artm_pty::PtySupervisor;
use artm_shell::{InterruptLevel, ShellDriver, ShellEvent, TurnOutcome, TurnRequest, TurnSeq};

use crate::turn::{DispatchFuture, ShellSide};

/// How long a dispatch waits for the shell to come back to a prompt after the
/// previous turn. Normally milliseconds; the bound is for a shell that is
/// genuinely busy, which is then refused by name.
const PROMPT_SETTLE: Duration = Duration::from_secs(5);

/// `ShellSide` over a live `ShellDriver`.
///
/// Holds the supervisor rather than taking it per call, which is the one place
/// this crate departs from `artm-shell`'s shape: [`ShellSide::dispatch`] is an
/// `async fn` whose future is boxed, and a future that borrowed both the driver
/// and a supervisor passed in beside it would need two lifetimes on a
/// dyn-compatible trait. One owner, one borrow.
#[derive(Debug)]
pub struct DriverShell<S: PtySupervisor> {
    driver: ShellDriver,
    sup: S,
    events: Vec<ShellEvent>,
}

impl<S: PtySupervisor> DriverShell<S> {
    #[must_use]
    pub const fn new(driver: ShellDriver, sup: S) -> Self {
        Self { driver, sup, events: Vec::new() }
    }

    /// Events the core produced that were not a turn boundary — a cwd change, a
    /// job finishing, a human command, framing degrading.
    ///
    /// Drained by the caller, because what to do with them is the daemon's
    /// business: artmd publishes them, a test collects them, and this crate has
    /// no opinion.
    pub fn drain_events(&mut self) -> Vec<ShellEvent> {
        std::mem::take(&mut self.events)
    }

    #[must_use]
    pub const fn driver(&self) -> &ShellDriver {
        &self.driver
    }

    pub fn driver_mut(&mut self) -> &mut ShellDriver {
        &mut self.driver
    }

    /// Step until the shell reports its first prompt, or `within` elapses.
    ///
    /// A turn dispatched before the first prompt is typed into a half-started
    /// shell, which is how a shell gets wedged, so the loop refuses to dispatch
    /// until this has returned.
    pub async fn wait_until_ready(&mut self, within: Duration) -> Result<()> {
        let deadline = Instant::now() + within;
        while !self.driver.shell().is_ready() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Unsupported(format!(
                    "the run's shell drew no prompt within {}s; its rc file may not have been \
                     sourced",
                    within.as_secs()
                )));
            }
            if let Ok(events) = tokio::time::timeout(left, self.driver.step(&mut self.sup)).await {
                self.sort(events?, None);
            }
        }
        Ok(())
    }

    /// Step until the shell is back at a prompt, or `within` elapses.
    ///
    /// A turn ends at the command's end record, and the prompt record that
    /// lets the next one be dispatched comes just after it. Unless both landed
    /// in the same read, that prompt record is still sitting unread when the
    /// turn returns, because nothing steps the driver between turns, and the
    /// next dispatch was refused as "not at a prompt", which stopped a run
    /// after its first command. Stepping until the prompt is seen closes
    /// that; a shell that is genuinely busy past `within` is still refused by
    /// `dispatch`, with that reason.
    async fn settle_at_prompt(&mut self, within: Duration) -> Result<()> {
        let deadline = Instant::now() + within;
        while !self.driver.shell().at_prompt() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Ok(events) = tokio::time::timeout(left, self.driver.step(&mut self.sup)).await {
                self.sort(events?, None);
            }
        }
        Ok(())
    }

    /// Separate turn boundaries from everything else.
    fn sort(&mut self, events: Vec<ShellEvent>, seq: Option<TurnSeq>) -> Option<TurnOutcome> {
        let mut out = None;
        for e in events {
            match e {
                ShellEvent::TurnEnded(s, outcome) if Some(s) == seq => out = Some(outcome),
                other => self.events.push(other),
            }
        }
        out
    }

    async fn run_turn(
        &mut self,
        req: &TurnRequest,
        deadline: Option<Duration>,
        ceiling: InterruptLevel,
    ) -> Result<TurnOutcome> {
        self.settle_at_prompt(PROMPT_SETTLE).await?;
        let now = Instant::now();
        let seq = self.driver.shell_mut().dispatch(&mut self.sup, req, now)?;
        let until = deadline.map(|d| now + d);
        let mut interrupted = false;

        loop {
            let wait = until.map(|u| u.saturating_duration_since(Instant::now()));
            let events = match wait {
                // Already past the deadline: interrupt once, then keep
                // stepping, because the outcome still has to come out of the
                // core.
                Some(w) if w.is_zero() && !interrupted => {
                    interrupted = true;
                    tracing::info!(%seq, "the turn outlived shell.turn_deadline; interrupting");
                    // ^C first, as a person would, and up the ladder no
                    // further than the configured ceiling.
                    match self.driver.shell_mut().interrupt_up_to(
                        &mut self.sup,
                        InterruptLevel::Int,
                        ceiling,
                    ) {
                        Ok(events) => events,
                        // The shell is already back in the foreground: the
                        // command ended as the deadline fired, and its end
                        // record is still to be read. That is a finished
                        // turn, not a failed run.
                        Err(Error::Refused(why)) => {
                            tracing::debug!(%seq, %why, "nothing left to interrupt");
                            Vec::new()
                        }
                        Err(e) => return Err(e),
                    }
                }
                Some(w) if !w.is_zero() => {
                    match tokio::time::timeout(w, self.driver.step(&mut self.sup)).await {
                        Ok(r) => r?,
                        Err(_elapsed) => Vec::new(),
                    }
                }
                _ => self.driver.step(&mut self.sup).await?,
            };
            let broken = events.iter().find_map(|e| match e {
                ShellEvent::Broken { reason } => Some(reason.clone()),
                _ => None,
            });
            if let Some(outcome) = self.sort(events, Some(seq)) {
                return Ok(outcome);
            }
            if let Some(reason) = broken {
                // Nothing further will arrive, so the turn's text is whatever
                // was captured and the framing is lost by definition.
                return Ok(TurnOutcome::FramingLost {
                    reason,
                    text: artm_shell::TurnText::empty(0),
                });
            }
        }
    }
}

impl<S: PtySupervisor> ShellSide for DriverShell<S> {
    fn is_ready(&self) -> bool {
        self.driver.shell().is_ready()
    }

    fn dispatch<'a>(
        &'a mut self,
        req: &'a TurnRequest,
        deadline: Option<Duration>,
        ceiling: InterruptLevel,
    ) -> DispatchFuture<'a> {
        Box::pin(self.run_turn(req, deadline, ceiling))
    }

    fn interrupt(&mut self, ceiling: InterruptLevel) -> Result<()> {
        let events = self.driver.shell_mut().interrupt_up_to(&mut self.sup, ceiling, ceiling)?;
        self.events.extend(events);
        Ok(())
    }

    fn note(&mut self) -> String {
        self.driver.shell().jobs_preamble(Instant::now())
    }
}
