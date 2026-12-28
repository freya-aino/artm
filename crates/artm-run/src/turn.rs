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
    CommandPolicy, Decision, OutputBrief, Provider, ToolSet, TurnDecision, TurnPrompt,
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

/// What one turn did, for whoever is watching it happen.
///
/// The loop used to report only where a run had got to, which is all a roster
/// line needs: a glyph and a state. It is not enough for anything that shows a
/// person the turn itself — a chat, a transcript view — because the three
/// things such a view is made of are consumed inside [`step`] and were thrown
/// away: what the model said, what it ran, and what came back.
///
/// Every field is **display-only**. `said` is the model's prose, `command` is
/// the text artm dispatched, and `outcome` is the text the model was shown
/// afterwards — the same string, so a reader sees what the model saw rather
/// than a second rendering of it. Nothing here is parsed, by anything, ever:
/// the facts a caller acts on are the `TaskState` on the step and the
/// `OutcomeClass` on the run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnReport {
    /// The sentence the model wrote before calling a tool, if it wrote one.
    pub said: Option<String>,
    /// The command artm dispatched, if the turn dispatched one.
    pub command: Option<String>,
    /// What the model was shown in the `tool_result`, elided as the budget
    /// elides it.
    pub outcome: Option<String>,
    /// Whether that result was marked as an error for the model.
    pub failed: bool,
}

/// One iteration of the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A command ran, its result was appended, and the run continues.
    Continued { state: TaskState, report: TurnReport },
    /// The model called `ask_user`. The run is `AwaitingInput` and the shell is
    /// free.
    ///
    /// `options` are the answers it offered to choose from, empty for none.
    Suspended { question: String, options: Vec<String>, report: TurnReport },
    /// The model called `finish`. The run is `Finished`, which is not terminal.
    Finished { summary: String, report: TurnReport },
    /// artm stopped the run: a refusal, a ceiling, or a shell that cannot be
    /// used. The reason is written for the human reading the roster.
    Stopped { state: TaskState, reason: String, report: TurnReport },
}

impl Step {
    /// Whether the loop should go round again.
    #[must_use]
    pub const fn continues(&self) -> bool {
        matches!(self, Self::Continued { .. })
    }

    /// What this turn did, for a view that shows the turn rather than the run.
    #[must_use]
    pub const fn report(&self) -> &TurnReport {
        match self {
            Self::Continued { report, .. }
            | Self::Suspended { report, .. }
            | Self::Finished { report, .. }
            | Self::Stopped { report, .. } => report,
        }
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
    // The early returns describe where the run already is, so their reports
    // are empty: no turn was taken, and a report is about a turn.
    if run.is_suspended() {
        return Ok(match run.question() {
            Some(q) => Step::Suspended {
                question: q.to_owned(),
                options: run.options().to_vec(),
                report: TurnReport::default(),
            },
            None => Step::Finished {
                summary: run.summary().unwrap_or_default().to_owned(),
                report: TurnReport::default(),
            },
        });
    }
    if run.state().is_terminal() {
        return Ok(Step::Stopped {
            state: run.state(),
            reason: run.stop_reason().unwrap_or("the run is over").to_owned(),
            report: TurnReport::default(),
        });
    }

    if let Err(stop) = run.begin_turn(now) {
        return Ok(Step::Stopped {
            state: run.state(),
            reason: stop.to_string(),
            report: TurnReport::default(),
        });
    }

    // What the call costs is read off the provider's ledger as a difference,
    // and kept on the run: a provider is rebuilt by `/key` and by a vendor
    // switch, and the run's ceilings must not reset with it.
    let before = provider.ledger().clone();
    let decision = {
        let prompt = TurnPrompt {
            conversation: run.conversation(),
            tools: shape.tools,
            policy: shape.policy,
        };
        provider.turn(&prompt).await
    };
    run.absorb_call(&before, provider.ledger(), Instant::now());
    // `Err` here means artm is wrong, so it propagates: a missing credential
    // or a malformed request will not fix itself on turn two. What it cost is
    // already counted.
    let decision = decision?;
    run.record_decision(&decision, now);
    let mut report = TurnReport { said: decision.narration.clone(), ..TurnReport::default() };

    let budget = run.settings().budget;
    let deadline = run.settings().turn.deadline;
    let ceiling = run.settings().turn.interrupt_ceiling;

    match decision.into_request(budget) {
        Some(req) => {
            if let artm_shell::TurnIntent::Command { command, .. } = &req.intent {
                report.command = Some(command.clone());
            }
            if !shell.is_ready() {
                // Nothing was dispatched, so nothing is owed an exit status.
                let reason = "the run's shell has not reached its first prompt, so no turn can be \
                     dispatched into it"
                    .to_owned();
                answer_all(run, &decision, &reason, true, shell)?;
                run.lose_the_thread(&reason);
                report.failed = true;
                return Ok(Step::Stopped { state: run.state(), reason, report });
            }
            let outcome = shell.dispatch(&req, deadline, ceiling).await?;
            run.record_outcome(&outcome);
            let (text, is_error) = render_outcome(&outcome);
            answer_all(run, &decision, &text, is_error, shell)?;
            report.outcome = Some(text);
            report.failed = is_error;
            Ok(Step::Continued { state: run.state(), report })
        }
        None => match &decision.decision {
            Decision::Act(artm_shell::TurnIntent::Question { text, options }) => {
                // The shell is left alone: a question never touches the PTY,
                // and the outstanding `ask_user` call is answered by the human,
                // through `Run::answer`.
                Ok(Step::Suspended { question: text.clone(), options: options.clone(), report })
            }
            Decision::Act(artm_shell::TurnIntent::Done { summary }) => {
                Ok(Step::Finished { summary: summary.clone(), report })
            }
            Decision::Refused(refusal) => {
                // Still answered: the refusal's own reason, written for the
                // model as much as for the roster.
                let reason = refusal.reason.clone();
                answer_all(run, &decision, &reason, true, shell)?;
                report.failed = true;
                Ok(Step::Stopped { state: run.state(), reason, report })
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
        // Not an error: nothing was malformed, a person said no. The model is
        // told plainly so that it asks or tries another way rather than
        // retrying the same command.
        TurnOutcome::Declined { reason } => (
            format!("[artm: nothing ran. The person watching declined this command: {reason}]"),
            false,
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
    let mut last = Step::Continued { state: run.state(), report: TurnReport::default() };
    for _ in 0..max_steps {
        last = step(run, provider, shell, shape, Instant::now()).await?;
        if !last.continues() {
            return Ok(last);
        }
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key as _, RunId};
    use artm_provider::{Conversation, Model, Recording, ReplayProvider, SystemPrompt, ToolSet};
    use artm_shell::{Budget, TurnText};
    use serde_json::{Value, json};

    /// A shell that runs nothing and says it finished.
    ///
    /// The seam this crate advertises and had never used: with a scripted
    /// provider on one side and this on the other, a whole turn runs with no
    /// network, no pty and no money. `turn.rs` had no tests at all before this
    /// — `Cargo.toml` says so in as many words — and these are the first.
    #[derive(Debug)]
    struct StubShell {
        ready: bool,
        /// What `dispatch` answers with, and what it was asked to run.
        exit: i32,
        output: String,
        dispatched: Vec<String>,
    }

    impl StubShell {
        fn new(output: &str) -> Self {
            Self { ready: true, exit: 0, output: output.to_owned(), dispatched: Vec::new() }
        }
    }

    impl ShellSide for StubShell {
        fn is_ready(&self) -> bool {
            self.ready
        }

        fn dispatch<'a>(
            &'a mut self,
            req: &'a TurnRequest,
            _deadline: Option<Duration>,
            _ceiling: InterruptLevel,
        ) -> DispatchFuture<'a> {
            Box::pin(async move {
                if let artm_shell::TurnIntent::Command { command, .. } = &req.intent {
                    self.dispatched.push(command.clone());
                }
                let mut text = TurnText::empty(80);
                text.body = self.output.clone();
                Ok(TurnOutcome::Finished { exit: self.exit, text, wall: Duration::from_secs(1) })
            })
        }

        fn interrupt(&mut self, _ceiling: InterruptLevel) -> Result<()> {
            Ok(())
        }
    }

    fn run_with(task: &str) -> Run {
        let cfg = artm_config::Config::default();
        let settings = crate::RunSettings::from_config(&cfg);
        let brief = Shape::brief(Budget::default());
        let conversation = Conversation::new(SystemPrompt::harness(ToolSet::full(), brief), task);
        Run::new(RunId::from_parts(1, 1), settings, conversation, Instant::now())
    }

    fn body(content: Value) -> Recording {
        Recording::Body(json!({
            "id": "msg_1",
            "model": "claude-opus-5-5",
            "stop_reason": "tool_use",
            "content": content,
            "usage": { "input_tokens": 100, "output_tokens": 10 },
        }))
    }

    fn says_and_runs(said: &str, command: &str) -> Recording {
        body(json!([
            { "type": "text", "text": said },
            {
                "type": "tool_use", "id": "toolu_1", "name": "bash",
                "input": { "command": command }
            }
        ]))
    }

    fn asks(question: &str) -> Recording {
        body(json!([
            {
                "type": "tool_use", "id": "toolu_2", "name": "ask_user",
                "input": { "question": question }
            }
        ]))
    }

    fn block_on<F: Future>(f: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, f)
    }

    /// What the report exists for: a view that shows the turn needs what the
    /// model said, what it ran, and what came back — and all three were being
    /// consumed inside `step` and thrown away.
    #[test]
    fn a_turn_reports_what_the_model_said_what_it_ran_and_what_came_back() {
        let mut run = run_with("fix the build");
        let mut provider = ReplayProvider::new(
            Model::Opus55,
            vec![says_and_runs("Running the tests.", "cargo test")],
        );
        let mut shell = StubShell::new("test result: ok. 12 passed");

        let step =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a scripted turn");

        assert!(matches!(step, Step::Continued { state: TaskState::Working, .. }), "{step:?}");
        let report = step.report();
        assert_eq!(report.said.as_deref(), Some("Running the tests."));
        assert_eq!(report.command.as_deref(), Some("cargo test"));
        let outcome = report.outcome.as_deref().expect("a dispatched turn has an outcome");
        assert!(outcome.contains("test result: ok"), "{outcome}");
        assert!(outcome.contains("[exit 0"), "the status the model was shown comes too: {outcome}");
        assert!(!report.failed);
        assert_eq!(shell.dispatched, vec!["cargo test".to_owned()]);
    }

    /// The report is the text the *model* was shown, not a second rendering of
    /// it, so a reader of the chat and the model cannot be looking at different
    /// things.
    #[test]
    fn the_reported_outcome_is_the_text_the_model_was_answered_with() {
        let mut run = run_with("fix the build");
        let mut provider =
            ReplayProvider::new(Model::Opus55, vec![says_and_runs("Looking.", "ls")]);
        let mut shell = StubShell::new("a-file\nb-file");

        let step =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a scripted turn");

        let answered = run
            .conversation()
            .messages()
            .last()
            .expect("the tool_result was appended")
            .content
            .first()
            .and_then(|v| v.get("content"))
            .and_then(Value::as_str)
            .expect("a tool_result carries its text")
            .to_owned();
        assert_eq!(step.report().outcome.as_deref(), Some(answered.as_str()));
    }

    /// A question is a turn that dispatched nothing: no command, no outcome,
    /// and the question itself is the step.
    #[test]
    fn a_question_reports_the_prose_without_a_command() {
        let mut run = run_with("fix the build");
        let mut provider = ReplayProvider::new(Model::Opus55, vec![asks("May I force-push?")]);
        let mut shell = StubShell::new("");

        let step =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a scripted turn");

        match &step {
            Step::Suspended { question, options, report } => {
                assert_eq!(question, "May I force-push?");
                assert!(options.is_empty(), "it offered no answers");
                assert_eq!(report.command, None, "nothing was dispatched");
                assert_eq!(report.outcome, None);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(run.state(), TaskState::AwaitingInput);
        assert!(shell.dispatched.is_empty(), "a question never touches the shell");
    }

    /// The answers a question offered reach the step, and stay with the run
    /// while it waits: asking again where it is gives them again.
    #[test]
    fn a_question_carries_its_options_into_the_step_and_the_run() {
        let mut run = run_with("fix the build");
        let offered = body(json!([{
            "type": "tool_use", "id": "toolu_2", "name": "ask_user",
            "input": { "question": "Rebase or merge?", "options": ["Rebase", "Merge"] }
        }]));
        let mut provider = ReplayProvider::new(Model::Opus55, vec![offered]);
        let mut shell = StubShell::new("");
        let first =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a scripted turn");
        assert!(
            matches!(&first, Step::Suspended { options, .. } if options == &["Rebase", "Merge"]),
            "{first:?}"
        );
        assert_eq!(run.options(), ["Rebase", "Merge"]);
        let again =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("already suspended");
        assert!(matches!(&again, Step::Suspended { options, .. } if options.len() == 2));
    }

    /// The step a run is already in describes the run, not a turn, so its
    /// report is empty rather than stale.
    #[test]
    fn a_step_that_took_no_turn_reports_nothing() {
        let mut run = run_with("fix the build");
        let mut provider = ReplayProvider::new(Model::Opus55, vec![asks("May I?")]);
        let mut shell = StubShell::new("");
        let _ =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("the question");

        // Suspended, and asked again without an answer: the second step takes
        // no turn and spends nothing.
        let again =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a suspended run is not an error");
        assert_eq!(again.report(), &TurnReport::default(), "{again:?}");
        assert!(matches!(again, Step::Suspended { .. }));
    }

    /// Answering is a human message in and a turn back out, which is the whole
    /// of what a chat does.
    #[test]
    fn an_answer_resumes_the_run_and_the_next_turn_reports_again() {
        let mut run = run_with("fix the build");
        let mut provider = ReplayProvider::new(
            Model::Opus55,
            vec![asks("May I force-push?"), says_and_runs("Pushing.", "git push --force")],
        );
        let mut shell = StubShell::new("done");

        let _ =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("the question");
        run.answer("yes, go ahead", Instant::now()).expect("a suspended run takes an answer");
        assert_eq!(run.state(), TaskState::Working);

        let step =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("the turn after the answer");
        assert_eq!(step.report().command.as_deref(), Some("git push --force"));
        assert_eq!(shell.dispatched, vec!["git push --force".to_owned()]);
    }

    /// A shell that is not at a prompt is a stop, and the report says what
    /// would have run — which is the thing a reader needs to decide whether to
    /// care.
    #[test]
    fn a_turn_into_a_shell_that_is_not_ready_reports_the_command_it_could_not_run() {
        let mut run = run_with("fix the build");
        let mut provider =
            ReplayProvider::new(Model::Opus55, vec![says_and_runs("Trying.", "cargo build")]);
        let mut shell = StubShell { ready: false, ..StubShell::new("") };

        let step =
            block_on(step(&mut run, &mut provider, &mut shell, Shape::default(), Instant::now()))
                .expect("a scripted turn");

        match &step {
            Step::Stopped { reason, report, .. } => {
                assert!(reason.contains("first prompt"), "{reason}");
                assert_eq!(report.command.as_deref(), Some("cargo build"));
                assert!(report.failed, "and the turn is marked as having failed");
            }
            other => panic!("{other:?}"),
        }
        assert!(shell.dispatched.is_empty());
    }
}
