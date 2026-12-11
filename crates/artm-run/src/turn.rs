//! The turn loop, and the one seam it needs.
//!
//! ```text
//! TurnPrompt -> provider.turn() -> into_request(budget) -> shell dispatch
//!            -> push_assistant(reply) -> a tool_result for every tool_use id
//!            -> repeat
//! ```
//!
//! Five lines, and every interesting decision in them is somebody else's: the
//! decision comes from `artm-provider`, the dispatch from `artm-shell`, the
//! budget from `artm-config`. What is left here is the composition, plus the
//! three things only this layer can know.
//!
//! **A question is cheap.** `TurnIntent::Question` and `TurnIntent::Done` never
//! reach the shell — [`TurnDecision::into_request`] returns `None` for both —
//! so there is no PTY interaction to interleave with a human and the shell is
//! simply free while the run waits for you. The loop does not dispatch, does
//! not interrupt, and does not poll: it returns [`Step::Suspended`] and stops.
//!
//! **Every `tool_use` id is answered, including after a refusal.** The assistant
//! turn is replayed verbatim, so a `tool_use` block with no matching
//! `tool_result` in the next user message is a 400 on the *following* request —
//! a failure one turn away from its cause. [`crate::Run::finish_turn`] refuses
//! rather than letting that happen, and the loop supplies a result for a refused
//! turn too: the refusal's own reason, with `is_error` set, which is what lets
//! the model recover instead of repeating itself.
//!
//! **The turn deadline is enforced here, because nothing else can.**
//! `AgentShell` bounds a command only by `async_after`, which *detaches*, and
//! `shell.turn_deadline` asks for an interrupt. So the loop asks the shell side
//! for a deadline and a ladder ceiling, and the shell side does the
//! interrupting — see [`ShellSide::interrupt`].
//!
//! ## The seam
//!
//! [`ShellSide`] is the one trait this crate adds, and it exists for the reason
//! `artm-pty` has `MockSupervisor` and `artm-shell` has its transcript replay:
//! the bugs live in the loop, and a loop that can only be driven by forking
//! bash on a pty inside a bubblewrap sandbox is a loop nobody tests. Its future
//! is boxed and `!Send` for exactly the reasons
//! [`artm_provider::Provider`]'s is.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use artm_core::{Result, TaskState};
use artm_provider::{
    CommandPolicy, Decision, OutputBrief, Provider, TurnPrompt, TurnDecision, ToolSet,
};
use artm_shell::{InterruptLevel, TurnOutcome, TurnRequest};

use crate::state::{Run, ToolResult};

/// A future returning a dispatched turn's outcome. `!Send` by construction.
pub type DispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<TurnOutcome>> + 'a>>;

/// Whatever runs a command for a run.
///
/// In production this is [`crate::DriverShell`], which is `artm_shell`'s
/// `ShellDriver` over a sandboxed bash on a pty. In the tests it is a scripted
/// shell driving the *real* `AgentShell` state machine over
/// `artm_pty::MockSupervisor`, so what is substituted is the fork and the
/// terminal, not the framing.
pub trait ShellSide: std::fmt::Debug {
    /// Whether the shell has reached its first prompt. A turn dispatched before
    /// that is typed into a half-started shell.
    fn is_ready(&self) -> bool;

    /// Run one command and return how it ended.
    ///
    /// Implementations enforce `deadline` themselves, because only the side
    /// holding the PTY can interrupt a command. `None` means no deadline.
    fn dispatch<'a>(
        &'a mut self,
        req: &'a TurnRequest,
        deadline: Option<Duration>,
        ceiling: InterruptLevel,
    ) -> DispatchFuture<'a>;

    /// Interrupt whatever is running, climbing no higher than `ceiling`.
    fn interrupt(&mut self, ceiling: InterruptLevel) -> Result<()>;

    /// The live-jobs note to prepend to the next turn's result, if any.
    ///
    /// Every turn carries it, so a job that never finishes stays visible rather
    /// than being forgotten after the turn that spawned it.
    fn note(&mut self) -> String {
        String::new()
    }
}

/// One iteration of the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A command ran, its result was appended, and the run continues.
    Continued { state: TaskState },
    /// The model called `ask_user`. The run is `AwaitingInput` and the shell is
    /// free.
    Suspended { question: String },
    /// The model called `finish`. The run is `Finished`, which is not terminal.
    Finished { summary: String },
    /// artm stopped the run: a refusal, a ceiling, or a shell that cannot be
    /// used. The reason is written for the human reading the roster.
    Stopped { state: TaskState, reason: String },
}

impl Step {
    /// Whether the loop should go round again.
    #[must_use]
    pub const fn continues(&self) -> bool {
        matches!(self, Self::Continued { .. })
    }
}

/// Everything the prompt needs that is not the conversation.
///
/// Rebuilt per turn from the run's settings rather than stored, because
/// `ToolSet` and `CommandPolicy` are part of the cached prefix and must be
/// byte-identical on every turn of a run: a value assembled from configuration
/// each time is a value that cannot drift when configuration reloads mid-run.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub tools: ToolSet,
    pub policy: CommandPolicy,
}

impl Default for Shape {
    fn default() -> Self {
        Self { tools: ToolSet::full(), policy: CommandPolicy::default() }
    }
}

impl Shape {
    /// The brief the model is told about how much output it will see.
    #[must_use]
    pub fn brief(budget: artm_shell::Budget) -> OutputBrief {
        budget.into()
    }
}

/// Take one turn.
///
/// Returns `Err` only when **artm** is wrong: the provider could not be used at
/// all, the conversation is malformed, the shell is gone. Everything the model
/// or the service did comes back as a [`Step`] with a reason, because those are
/// facts about a run that the user needs to see in the roster.
pub async fn step(
    run: &mut Run,
    provider: &mut dyn Provider,
    shell: &mut dyn ShellSide,
    shape: Shape,
    now: Instant,
) -> Result<Step> {
    if run.is_suspended() {
        return Ok(match run.question() {
            Some(q) => Step::Suspended { question: q.to_owned() },
            None => Step::Finished {
                summary: run.summary().unwrap_or_default().to_owned(),
            },
        });
    }
    if run.state().is_terminal() {
        return Ok(Step::Stopped {
            state: run.state(),
            reason: run.stop_reason().unwrap_or("the run is over").to_owned(),
        });
    }

    if let Err(stop) = run.begin_turn(provider.ledger(), now) {
        return Ok(Step::Stopped { state: run.state(), reason: stop.to_string() });
    }

    let decision = {
        let prompt = TurnPrompt {
            conversation: run.conversation(),
            tools: shape.tools,
            policy: shape.policy,
        };
        // `Err` here means artm is wrong, so it propagates: a missing
        // credential or a malformed request will not fix itself on turn two.
        provider.turn(&prompt).await?
    };
    run.record_decision(&decision, now);

    let budget = run.settings().budget;
    let deadline = run.settings().turn.deadline;
    let ceiling = run.settings().turn.interrupt_ceiling;

    match decision.into_request(budget) {
        Some(req) => {
            if !shell.is_ready() {
                // Nothing was dispatched, so nothing is owed an exit status.
                let reason =
                    "the run's shell has not reached its first prompt, so no turn can be \
                     dispatched into it"
                        .to_owned();
                answer_all(run, &decision, &reason, true, shell)?;
                run.lose_the_thread(&reason);
                return Ok(Step::Stopped { state: run.state(), reason });
            }
            let outcome = shell.dispatch(&req, deadline, ceiling).await?;
            run.record_outcome(&outcome);
            let (text, is_error) = render_outcome(&outcome);
            answer_all(run, &decision, &text, is_error, shell)?;
            Ok(Step::Continued { state: run.state() })
        }
        None => match &decision.decision {
            Decision::Act(artm_shell::TurnIntent::Question { text }) => {
                // The shell is left alone: a question never touches the PTY,
                // and the outstanding `ask_user` call is answered by the human,
                // through `Run::answer`.
                Ok(Step::Suspended { question: text.clone() })
            }
            Decision::Act(artm_shell::TurnIntent::Done { summary }) => {
                Ok(Step::Finished { summary: summary.clone() })
            }
            Decision::Refused(refusal) => {
                // Still answered: the refusal's own reason, written for the
                // model as much as for the roster.
                let reason = refusal.reason.clone();
                answer_all(run, &decision, &reason, true, shell)?;
                Ok(Step::Stopped { state: run.state(), reason })
            }
            // A command that produced no request is impossible --
            // `into_request` returns `Some` for exactly this variant -- but an
            // unreachable path that lies is worse than one that says so.
            Decision::Act(artm_shell::TurnIntent::Command { .. }) => {
                Err(artm_core::Error::Unsupported(
                    "a command decision produced no shell turn request; artm-provider and \
                     artm-shell disagree about which intents reach the shell"
                        .into(),
                ))
            }
        },
    }
}

/// Answer every outstanding `tool_use` id with the same body.
///
/// The first id gets `text`; any others get a sentence saying they were not
/// acted on, which is the honest answer for a turn refused *for* carrying two
/// calls.
fn answer_all(
    run: &mut Run,
    decision: &TurnDecision,
    text: &str,
    is_error: bool,
    shell: &mut dyn ShellSide,
) -> Result<()> {
    let note = shell.note();
    let results: Vec<ToolResult> = decision
        .tool_use_ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            if i == 0 {
                ToolResult { tool_use_id: id.clone(), text: text.to_owned(), is_error }
            } else {
                ToolResult::error(
                    id,
                    "Not acted on: a turn carries one decision, and this one carried more \
                     than one.",
                )
            }
        })
        .collect();
    run.finish_turn(&results, Some(&note))
}

/// What the model is told about how its command ended.
///
/// The exit status is in the text rather than in a field because the model's
/// only tool is bash and the only channel it reads is this string. `is_error` is
/// reserved for turns where artm could not do what was asked — a shell that was
/// not free, framing that broke — and deliberately **not** set for a non-zero
/// exit: a failing test is ordinary information to an agent, and flagging it as
/// a tool error teaches the model that its own command was malformed.
#[must_use]
pub fn render_outcome(outcome: &TurnOutcome) -> (String, bool) {
    match outcome {
        TurnOutcome::Finished { exit, text, wall } => {
            let mut s = format!("[exit {exit} after {}s]\n", wall.as_secs());
            s.push_str(&text.body);
            (s, false)
        }
        TurnOutcome::Detached { job, text, after } => {
            let mut s = format!(
                "[artm: this command was still running after {}s and has been backgrounded as \
                 job {job}. Your shell is free; poll the job with ordinary bash.]\n",
                after.as_secs()
            );
            s.push_str(&text.body);
            (s, false)
        }
        TurnOutcome::Interrupted { signal, text, note } => {
            let mut s = format!("[artm: interrupted with signal {signal}. {note}]\n");
            s.push_str(&text.body);
            (s, false)
        }
        TurnOutcome::ShellUnavailable { holder } => (
            format!(
                "[artm: nothing ran. The shell is held by {holder}, so your command was not \
                 dispatched. Try again.]"
            ),
            true,
        ),
        TurnOutcome::FramingLost { reason, text } => {
            let mut s = format!(
                "[artm: this turn's framing broke ({reason}), so the exit status is unknown \
                 and the output below may be incomplete or may include someone else's.]\n"
            );
            s.push_str(&text.body);
            (s, true)
        }
    }
}

/// Drive the loop until it stops, or until `max_steps` turns have been taken.
///
/// `max_steps` is a guard against a bug in this crate rather than a policy knob:
/// the policy ceiling is `run.max_turns`, enforced in [`crate::Limits`], and a
/// loop that ignored it would be a loop that spent a user's money on artm's
/// mistake. Returns the last [`Step`].
pub async fn drive(
    run: &mut Run,
    provider: &mut dyn Provider,
    shell: &mut dyn ShellSide,
    shape: Shape,
    max_steps: u32,
) -> Result<Step> {
    let mut last = Step::Continued { state: run.state() };
    for _ in 0..max_steps {
        last = step(run, provider, shell, shape, Instant::now()).await?;
        if !last.continues() {
            return Ok(last);
        }
    }
    Ok(last)
}
