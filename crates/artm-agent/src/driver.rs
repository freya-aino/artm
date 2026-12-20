//! The loop: one task, two channels, and a conversation in the middle.
//!
//! The run, the provider and the shell live in here and nothing else touches
//! them; the interface owns the transcript and the composer and never touches
//! these. Between the two are two channels — [`Control`] in, [`Update`] out —
//! and that is the whole of the coupling.
//!
//! **Why channels rather than one object the interface calls into.** A turn is
//! an `await` that can last minutes, and the thing it borrows mutably is
//! everything: the run, the provider, the shell. An interface that called
//! `step()` directly could not read a keystroke until the turn came back, which
//! for a chat is the one unacceptable behaviour. With the loop in a task of its
//! own, the interface is free the whole time the model is thinking, and what
//! arrives from the model arrives as a message like any other. `artmd` runs its
//! own loop in exactly this shape, for the same reason.
//!
//! **What a control can and cannot do.** A control is honoured **between
//! turns**: the loop drains the channel before spending another model call, and
//! an interrupt that arrives mid-turn takes effect when that turn ends. This is
//! a real limitation and it is not the one it looks like — a command that runs
//! away is stopped by the turn deadline and the interrupt ladder *inside*
//! `artm-shell`, which owns the pty and is the only thing that can; what waits
//! is artm's own idea of "stop asking the model". The alternative is sharing the
//! shell between the loop and the interface, and two owners of one pty is the
//! failure `artm-shell`'s lease exists to prevent.

use std::time::Instant;

use artm_core::TaskState;
use artm_provider::Provider;
use artm_provider::conv::Conversation;
use artm_run::{Run, Shape, ShellSide, Step, TurnReport};
use tokio::sync::mpsc;

use crate::chat::Entry;
use crate::report::{Reporter, state as report_for};

/// What the interface tells the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// A message from the person. Answers an outstanding question, or starts
    /// the run talking again after it finished.
    Answer(String),
    /// Stop what is running, as `^C` in a shell would.
    Interrupt,
    /// Stop the run and end the loop.
    Stop,
    /// One of the composer's `/` commands that acts on the run rather than on
    /// the interface — `/transcript`, `/clear`, `/retry`, `/stop`.
    ///
    /// Forwarded rather than answered because the interface does not own the
    /// run: it has no transcript path, no conversation and no turn to retry.
    /// The alternative was for the loop to grow its own command vocabulary,
    /// which would put half of `/` in one file and half in another and leave
    /// the user with no single place to look.
    Command(crate::command::Command, String),
}

/// What the loop tells the interface.
/// Running token totals for a conversation, as the vendor reported them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    /// Every prompt token sent, cached or not.
    pub input: u64,
    /// The part of `input` the vendor served from its cache. Zero from a
    /// vendor that does not say.
    pub cached: u64,
    pub output: u64,
    /// Turns that came back with usage on them.
    pub turns: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// Something to put in the transcript.
    Entry(Entry),
    /// Where the run has got to, for the status row.
    State(TaskState),
    /// The tokens this run has used so far, as the vendor reported them.
    ///
    /// Tokens and nothing else: a vendor reports usage, and that is what is
    /// shown.
    Tokens(Tokens),
    /// What the last turn put in front of the model, and the window it had.
    ///
    /// Separate from [`Self::Tokens`] because it answers a different question:
    /// that is a running total, and this is the last prompt. The footer shows
    /// it as context *remaining*.
    ///
    /// The **last** turn's prompt rather than a running total, because that is
    /// what the context window actually holds: a sum over turns is a number
    /// about the bill, and this is a number about how much room is left.
    Context { used: u64, window: u32 },
    /// artm is wrong and the loop has stopped. Not a model refusal — those are
    /// an [`Entry`] — but a credential that cannot be read, a malformed
    /// conversation, a shell that is gone.
    Failed(String),
    /// The command in the shell this instant, or `None` between commands.
    ///
    /// Sent by `Watched`, which sits between the loop and the shell and so
    /// knows the one thing the transcript cannot say until afterwards: what is
    /// running *now*. An `Entry::Ran` is written when a command has already
    /// finished, so a transcript can say what an agent did and never what it
    /// is doing. The transcript is a record; this is a light.
    Running(Option<String>),
    /// A new conversation has begun: what is on the screen belongs to the old
    /// one.
    ///
    /// Sent by `/clear`, and the reason it is an update rather than a note with
    /// a special meaning is that the interface owns the screen and the loop
    /// owns the conversation. The loop puts the conversation aside; the screen
    /// drops what was drawn of it, command answers included. The record of it
    /// survives on disk, where `/clear` rotates the transcript file.
    Cleared,
    /// A command is waiting for a person's yes or no before it runs, because
    /// the mode in force asks. See [`crate::mode`]. Answered on the gate's own
    /// channel, not the control channel, because the loop is in the middle of
    /// a turn and does not read that one until the turn is over.
    Approve(String),
    /// Every uncommitted file in the worktree, as a sample taken outside this
    /// loop. Carried here so one channel describes the whole agent rather than
    /// two, and so the interface stays a thing that is told rather than a thing
    /// that asks.
    Changes(Vec<artm_worktree::worktree::FileChange>),
    /// What a vendor said it serves, for the model picker a bare `/model`
    /// opens. `vendor` is its label, for the picker's heading.
    Models { vendor: String, ids: Vec<String> },
    /// The loop is over and nothing further will arrive.
    Ended,
}

/// How many turns one run may take before this loop refuses to go round again.
///
/// A guard against a bug here rather than a policy knob: the policy ceiling is
/// `run.max_turns` in the configuration, enforced inside `artm-run`, and a loop
/// that ignored it would spend a user's money on artm's mistake.
pub const MAX_STEPS: u32 = 10_000;

/// How many commands in a row may be declined before the loop stops asking the
/// model for another.
///
/// A decline is a full model call that ran nothing, so a gate that answers no
/// forever -- an interface whose approval channel has closed answers no to
/// everything, at once -- is a run spending money and doing nothing, bounded
/// only by `MAX_STEPS`. Four is the same order as the interrupt ceiling and for
/// the same reason: a machine answering no forever is a stopped run wearing a
/// working one's clothes, and a person who has said no four times running has
/// more to say than "no".
pub const DECLINE_CEILING: u32 = 4;

/// A shell that says when it is running something.
///
/// The loop learns what a turn did when the turn is over, which is too late
/// for anything that shows a person what is happening *while* it happens: a
/// command that takes two minutes is two minutes of an interface that knows
/// only "working". The one place that knows better is the call into the shell,
/// so this wraps it -- one `Using` before, one after, and the command itself
/// unchanged.
///
/// A decorator rather than a signal inside `artm-run` because the fact is
/// about **this interface**, not about a run: `artmd` herds runs and has no
/// pane to light up, and a channel pushed down into the turn machinery would
/// have to be threaded through every caller and faked in every test.
///
/// `dispatch` is called for a command and for nothing else -- a question and a
/// finish never reach a shell -- so what this reports is the bash tool,
/// exactly, and it never reports one the agent is not in. The command text is
/// the one artm dispatched, the same string the transcript will carry when the
/// turn is over, so the pane and the transcript cannot disagree about what ran.
#[derive(Debug)]
struct Watched<S> {
    inner: S,
    updates: mpsc::UnboundedSender<Update>,
    gate: Option<Gate>,
    /// Commands declined since the last one that ran. See [`DECLINE_CEILING`].
    declined_in_a_row: u32,
}

/// What stands between a command and the shell when a person wants a say.
///
/// `None` in a [`Harness`] means no gate at all: every command runs, which is
/// what a test that is not about approvals wants and what `auto` means.
#[derive(Debug)]
pub struct Gate {
    /// The mode in force, read at the moment a command is about to run.
    pub mode: crate::mode::Shared,
    /// A yes or a no, one per [`Update::Approve`].
    pub approvals: mpsc::UnboundedReceiver<bool>,
}

impl<S: ShellSide> ShellSide for Watched<S> {
    fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    fn dispatch<'a>(
        &'a mut self,
        req: &'a artm_shell::TurnRequest,
        deadline: Option<std::time::Duration>,
        ceiling: artm_shell::InterruptLevel,
    ) -> artm_run::DispatchFuture<'a> {
        Box::pin(async move {
            let updates = self.updates.clone();
            if let artm_shell::TurnIntent::Command { command, .. } = &req.intent {
                // Every command is inspected for actions that reach *outside*
                // the run's perimeter (artm's own control plane, a nested
                // namespace, the user's credentials, signalling the user's
                // other processes). The sandbox is the real boundary; this
                // makes the attempt visible and, when there is a person to ask,
                // escalates it to an approval even in a mode that would not
                // otherwise ask. An ordinary in-perimeter command yields
                // nothing here and is untouched.
                let tripwires = crate::tripwire::inspect(command);
                if !tripwires.is_empty() {
                    let _ = updates.send(Update::Entry(Entry::Note {
                        text: crate::tripwire::describe(&tripwires),
                    }));
                }
                // Taken whatever else asks, so a question owed by `a` is spent
                // on this command and not saved for one that was asked anyway.
                let one_more = self.gate.as_ref().is_some_and(|g| g.mode.take_one_more());
                if let Some(gate) = self.gate.as_mut()
                    && (gate.mode.get().asks() || one_more || !tripwires.is_empty())
                {
                    // A yes left over from a question nobody is asking any
                    // more must not answer this one.
                    while gate.approvals.try_recv().is_ok() {}
                    let _ = updates.send(Update::Approve(command.clone()));
                    // A closed channel is an interface that has gone, and a
                    // command nobody approved does not run.
                    if !gate.approvals.recv().await.unwrap_or(false) {
                        self.declined_in_a_row = self.declined_in_a_row.saturating_add(1);
                        return Ok(artm_shell::TurnOutcome::Declined {
                            reason: "they said no. Ask them what they would rather, or try \
                                     another way"
                                .to_owned(),
                        });
                    }
                }
                self.declined_in_a_row = 0;
                let _ = updates.send(Update::Running(Some(command.clone())));
            }
            let outcome = self.inner.dispatch(req, deadline, ceiling).await;
            // Sent whatever the command did, including when it failed: a light
            // that only goes out on success is a light that stays on.
            let _ = updates.send(Update::Running(None));
            outcome
        })
    }

    fn interrupt(&mut self, ceiling: artm_shell::InterruptLevel) -> artm_core::Result<()> {
        self.inner.interrupt(ceiling)
    }

    fn note(&mut self) -> String {
        self.inner.note()
    }
}

/// Drive one agent until it is told to stop or runs out of turns.
///
/// Returns when the control channel closes, a `Stop` arrives, or artm itself is
/// wrong. Everything the model or the shell did is an [`Update`] on the way
/// past, because those are facts about the conversation the person is having.
#[allow(clippy::too_many_arguments)]
pub async fn drive<P: Provider, S: ShellSide>(
    mut run: Run,
    mut provider: P,
    shell: S,
    shape: Shape,
    gate: Option<Gate>,
    reporter: &Reporter,
    mut control: mpsc::UnboundedReceiver<Control>,
    updates: &mpsc::UnboundedSender<Update>,
) {
    let mode = gate.as_ref().map(|g| g.mode.clone());
    // What a message is sent as: plan mode carries its instruction with it.
    let wrap = |text: &str| mode.as_ref().map_or_else(|| text.to_owned(), |m| m.get().wrap(text));
    let mut shell = Watched { inner: shell, updates: updates.clone(), gate, declined_in_a_row: 0 };
    let mut announced: Option<TaskState> = None;
    // Whether the person has been told the transcript stopped being written.
    let mut fault_told = false;
    // `/clear` has been asked for and the next message typed is the new
    // objective. Held here rather than in `Run` because it is a fact about the
    // *conversation with the person*, not about the run: the run still has its
    // identity, its budget and its shell.
    let mut awaiting_new_task = false;
    // Where the conversation stood before the last turn opened, so `/retry`
    // can rewind to exactly there. `None` until a turn has been taken.
    let mut before_last_turn: Option<usize> = None;
    for _ in 0..MAX_STEPS {
        // Waiting on a person: the one state where nothing is spent and the
        // loop blocks outright. A run that has finished is here too, because
        // `Finished` is not terminal — answering it puts it back to work.
        while run.is_suspended() || run.state().is_terminal() || awaiting_new_task {
            announce(updates, reporter, &mut announced, run.state(), question_of(&run));
            match control.recv().await {
                Some(Control::Answer(text)) => {
                    // A cleared conversation has no objective, and the first
                    // message typed is it -- the same idiom the agent starts
                    // with, which is why it needs no explaining the second
                    // time.
                    if awaiting_new_task {
                        say(updates, Update::Entry(Entry::You { text: text.clone() }));
                        let conversation =
                            Conversation::new(run.conversation().system().clone(), wrap(&text));
                        match run.restart(conversation, provider.model(), Instant::now()) {
                            Ok(()) => {
                                awaiting_new_task = false;
                                before_last_turn = None;
                            }
                            Err(e) => say(
                                updates,
                                Update::Entry(Entry::Note {
                                    text: format!("the conversation was not replaced: {e}"),
                                }),
                            ),
                        }
                        continue;
                    }
                    if run.state().is_terminal() {
                        say(
                            updates,
                            // The ways on, named: this note used to say
                            // "start another agent" and never how to leave,
                            // to a person in a pane where nothing they typed
                            // would do anything any more.
                            Update::Entry(Entry::Note {
                                text: "this run is over - `/clear` starts a new conversation \
                                       in this pane; `/quit` (or ^D on an empty line) ends this \
                                       agent"
                                    .to_owned(),
                            }),
                        );
                        continue;
                    }
                    say(updates, Update::Entry(Entry::You { text: text.clone() }));
                    if let Err(e) = run.answer(wrap(&text), Instant::now()) {
                        say(updates, Update::Entry(Entry::Note { text: e.to_string() }));
                    }
                }
                Some(Control::Interrupt) => {
                    say(
                        updates,
                        Update::Entry(Entry::Note {
                            text: "nothing is running to interrupt".to_owned(),
                        }),
                    );
                }
                Some(Control::Command(command, argument)) => run_command(
                    &command,
                    &argument,
                    &mut run,
                    &mut shell,
                    &provider,
                    updates,
                    reporter,
                    &mut announced,
                    &mut awaiting_new_task,
                    &mut before_last_turn,
                ),
                Some(Control::Stop) | None => {
                    say(updates, Update::Ended);
                    return;
                }
            }
        }

        // A control that arrived while the last turn was in flight, honoured
        // before another model call is paid for. See the module doc.
        match control.try_recv() {
            Ok(Control::Stop) => {
                let _ = shell.interrupt(artm_shell::InterruptLevel::Kill);
                run.kill("you stopped this agent");
                announce(updates, reporter, &mut announced, run.state(), None);
                say(updates, Update::Ended);
                return;
            }
            Ok(Control::Interrupt) => {
                let _ = shell.interrupt(artm_shell::InterruptLevel::Int);
                say(updates, Update::Entry(Entry::Note { text: "interrupted".to_owned() }));
            }
            Ok(Control::Answer(text)) => {
                // Mid-turn typing: the run is working, so there is no question
                // outstanding to answer. Said rather than swallowed.
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: format!("not sent — the agent is working, not waiting: {text:?}"),
                    }),
                );
            }
            Ok(Control::Command(command, argument)) => run_command(
                &command,
                &argument,
                &mut run,
                &mut shell,
                &provider,
                updates,
                reporter,
                &mut announced,
                &mut awaiting_new_task,
                &mut before_last_turn,
            ),
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => {
                say(updates, Update::Ended);
                return;
            }
        }

        // A `/stop` that arrived mid-turn has ended the run: back to waiting,
        // where a run that is over waits, rather than another model call.
        if awaiting_new_task || run.state().is_terminal() {
            continue;
        }
        announce(updates, reporter, &mut announced, run.state(), None);
        // Recorded before the turn opens, which is the only moment the
        // conversation is in a shape `/retry` can rewind to: it ends on a user
        // message, and nothing of this turn has been appended yet.
        before_last_turn = Some(run.conversation_len());
        let step = match artm_run::step(&mut run, &mut provider, &mut shell, shape, Instant::now())
            .await
        {
            Ok(step) => step,
            Err(e) => {
                // artm is wrong. The transcript keeps what happened up to here
                // and the interface says so; retrying would spend money on a
                // mistake that will not fix itself.
                //
                // Announced as `Failed` as well, to the header and to the
                // multiplexer both: the error ends the run, and a state that
                // still read `working` would be a light left on in an empty
                // room.
                say(updates, Update::Failed(e.to_string()));
                announce(updates, reporter, &mut announced, TaskState::Failed, Some(e.to_string()));
                say(updates, Update::Ended);
                return;
            }
        };
        for entry in entries_for(&step) {
            say(updates, Update::Entry(entry));
        }
        // A transcript that stopped being written is the one failure the loop
        // can neither fix nor hide: the conversation is intact and the run will
        // not come back after a restart. `Run` keeps the fault from the first
        // failed append, so this is said once, on the turn it happened.
        if !fault_told && let Some(fault) = run.transcript_fault() {
            let text = format!(
                "this run is no longer being written down, so it cannot be recovered: {fault}"
            );
            fault_told = true;
            say(updates, Update::Entry(Entry::Note { text }));
        }
        let ledger = provider.ledger();
        say(
            updates,
            Update::Tokens(Tokens {
                input: ledger.usage.prompt_tokens(),
                cached: ledger.usage.cache_read_input_tokens,
                output: ledger.usage.output_tokens,
                turns: ledger.turns,
            }),
        );
        if let Some(last) = &ledger.last {
            say(
                updates,
                Update::Context {
                    used: last.usage.prompt_tokens(),
                    window: last.model.context_window(),
                },
            );
        }
        if shell.declined_in_a_row >= DECLINE_CEILING && !run.state().is_terminal() {
            // Stopped rather than paused: a run has no way to wait on a person
            // except a question the model asked. The loop then waits as it
            // does for any run that is over, so `/clear` still starts again in
            // this pane.
            let why = format!(
                "{DECLINE_CEILING} commands in a row were declined with nothing run in between, \
                 so artm stopped asking the model for more. `/clear` starts a new conversation \
                 in this pane; in ask mode, Shift+Tab changes how much it may do unasked"
            );
            shell.declined_in_a_row = 0;
            run.fail(&why);
            say(updates, Update::Failed(why));
        }
        announce(updates, reporter, &mut announced, run.state(), question_of(&run));
    }
    // The run is failed, not only told goodbye: a loop that ends here used to
    // leave the run `Working`, so the multiplexer went on listing a run that
    // nothing was driving, with no reason on it.
    let why = format!("this agent has taken {MAX_STEPS} turns and artm has stopped asking");
    run.fail(&why);
    say(updates, Update::Failed(why.clone()));
    announce(updates, reporter, &mut announced, run.state(), Some(why));
    say(updates, Update::Ended);
}

/// The transcript entries one step produced, in the order they happened.
///
/// The model's prose comes before what it did, because that is the order it
/// wrote them in and the sentence is usually what makes the command make sense.
#[must_use]
pub fn entries_for(step: &Step) -> Vec<Entry> {
    let report: &TurnReport = step.report();
    let mut out = Vec::new();
    // What the step ends on, when it ends on words: a question or a summary.
    // A model that ends its turn with plain text has that text taken as its
    // question, and the same text is also its narration -- so the transcript
    // drew the sentence twice, once as prose and once as the question. The
    // closing entry is the one that carries the meaning, so the prose goes
    // whenever the closing entry already says it.
    let closing = match step {
        Step::Suspended { question, .. } => Some(question.trim()),
        Step::Finished { summary, .. } => Some(summary.trim()),
        Step::Continued { .. } | Step::Stopped { .. } => None,
    };
    if let Some(said) = &report.said {
        let said = said.trim();
        let repeated = closing.is_some_and(|c| !c.is_empty() && (c == said || c.contains(said)));
        if !said.is_empty() && !repeated {
            out.push(Entry::Said { text: said.to_owned() });
        }
    }
    if let Some(command) = &report.command {
        out.push(Entry::Ran {
            command: command.clone(),
            outcome: report.outcome.clone().unwrap_or_default(),
            failed: report.failed,
        });
    }
    match step {
        Step::Continued { .. } => {}
        Step::Suspended { question, .. } => {
            out.push(Entry::Asked { question: question.clone() });
        }
        Step::Finished { summary, .. } => out.push(Entry::Done { summary: summary.clone() }),
        Step::Stopped { reason, .. } => out.push(Entry::Stopped { reason: reason.clone() }),
    }
    out
}

/// Tell the interface, and the multiplexer, where the run is — once per change.
///
/// Once per *change* on purpose: a report is a transition, and a harness that
/// reconnected to the daemon on every turn of a long run would be a connection
/// storm nobody asked for.
fn announce(
    updates: &mpsc::UnboundedSender<Update>,
    reporter: &Reporter,
    announced: &mut Option<TaskState>,
    state: TaskState,
    note: Option<String>,
) {
    if *announced == Some(state) {
        return;
    }
    *announced = Some(state);
    say(updates, Update::State(state));
    if let Err(e) = reporter.report(&report_for(state, note)) {
        // The multiplexer not hearing about this agent is not the agent's
        // problem, and it is certainly not the user's: it is said in the
        // transcript, once, and the run carries on.
        say(
            updates,
            Update::Entry(Entry::Note {
                text: format!("could not tell artm what this agent is doing: {e}"),
            }),
        );
    }
}

/// Answer one of the four commands that act on the run.
///
/// These live here rather than in the interface because the interface does not
/// own the run: it has no transcript path, no conversation and no turn to take
/// again. The other seven are answered in [`crate::screen`], and the division
/// is exactly "does answering this need the run" — which is why the vocabulary
/// itself is in [`crate::command`], one table that both halves read, so the
/// user still has one place to look.
#[allow(clippy::too_many_arguments)]
fn run_command<P: Provider, S: ShellSide>(
    command: &crate::command::Command,
    argument: &str,
    run: &mut Run,
    shell: &mut S,
    provider: &P,
    updates: &mpsc::UnboundedSender<Update>,
    reporter: &Reporter,
    announced: &mut Option<TaskState>,
    awaiting_new_task: &mut bool,
    before_last_turn: &mut Option<usize>,
) {
    use crate::command::Command;
    let _ = argument;
    match command {
        Command::Transcript => {
            let text = match run.transcript_fault() {
                Some(fault) => format!(
                    "this run is NOT being written down, so it cannot be recovered: {fault}"
                ),
                None => format!(
                    "{} turn(s) written to the run directory as {}",
                    run.turns(),
                    artm_run::transcript::TRANSCRIPT_FILE
                ),
            };
            say(updates, Update::Entry(Entry::Note { text }));
        }
        // **`/stop` ends the run**, which is what its name says and what a
        // person typing it to halt a runaway agent means. It used to send one
        // `SIGINT` and say `interrupted` -- even with nothing running -- and
        // the loop then went on to the model's next turn. The interrupt is
        // still `^C`'s; this is `Control::Stop`'s kill without its leaving:
        // the run is over, the pane and the loop stay, and `/clear` starts a
        // new conversation in it.
        Command::Stop => {
            if run.state().is_terminal() {
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: "this run is already over - `/clear` starts a new conversation \
                               here, `/quit` ends this agent"
                            .to_owned(),
                    }),
                );
            } else {
                let _ = shell.interrupt(artm_shell::InterruptLevel::Kill);
                run.kill("you stopped this agent");
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: "stopped. The run is over and the pane stays: `/clear` starts a \
                               new conversation here, `/quit` ends this agent"
                            .to_owned(),
                    }),
                );
            }
        }
        Command::Clear => {
            if *awaiting_new_task {
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: "already cleared - type what this agent should do now".to_owned(),
                    }),
                );
            } else {
                // The conversation is not replaced here, because there is
                // nothing to replace it with yet: a `Conversation` needs an
                // objective and the person has not given one. So the loop is
                // told to wait, and the next message typed becomes the new
                // conversation's first message.
                *awaiting_new_task = true;
                // The fold first, so the note that says what happened is the
                // first thing under it rather than the last thing above it.
                say(updates, Update::Cleared);
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: "cleared. The agent remembers nothing of the old conversation; \
                               the worktree, the shell and the turn budget are kept, and the \
                               old transcript file is put aside rather than deleted. Type what \
                               this agent should do now."
                            .to_owned(),
                    }),
                );
            }
        }
        Command::Retry => match before_last_turn.and_then(|len| {
            // Only a real rewind counts. If nothing was appended since the
            // turn opened there is nothing to take back, and re-asking would
            // be an ordinary turn wearing a command's name.
            (len < run.conversation_len()).then(|| run.conversation_prefix(len))?
        }) {
            None => say(
                updates,
                Update::Entry(Entry::Note {
                    text: "there is no turn to take again yet".to_owned(),
                }),
            ),
            Some(rewound) => match run.restart(rewound, provider.model(), Instant::now()) {
                Ok(()) => {
                    // The point rewound to is now the end of the conversation,
                    // so a second `/retry` before the next turn has nothing to
                    // take back rather than rewinding twice.
                    *before_last_turn = None;
                    // Where, not only that: `/transcript` names files and
                    // this note used to name none.
                    let text = match run.put_aside_transcript() {
                        Some(path) => format!(
                            "rewound to just before the last turn; asking again. What was \
                             thrown away is in {}.",
                            path.display()
                        ),
                        None => "rewound to just before the last turn; asking again. This run \
                                 is not written down, so what was thrown away is gone."
                            .to_owned(),
                    };
                    say(updates, Update::Entry(Entry::Note { text }));
                }
                Err(e) => say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: format!("the last turn could not be taken back: {e}"),
                    }),
                ),
            },
        },
        // Answered in the interface; forwarded here only if the split ever
        // moves, and harmless to ignore.
        _ => {}
    }
    announce(updates, reporter, announced, run.state(), question_of(run));
}

/// What the run is waiting on, if it is waiting.
fn question_of(run: &Run) -> Option<String> {
    run.question().map(ToOwned::to_owned)
}

/// Send, ignoring a closed channel: the interface has gone, and the loop's next
/// turn around will see the control channel closed and stop.
fn say(updates: &mpsc::UnboundedSender<Update>, update: Update) {
    let _ = updates.send(update);
}

/// A run, a provider and a shell, assembled.
///
/// Exists so the binary's assembly and a test's assembly hand [`drive`] the
/// same shape, and so the one unavoidable `Result` in the assembly is returned
/// where it can be reported rather than inside a task nobody is awaiting.
#[derive(Debug)]
pub struct Harness<P: Provider, S: ShellSide> {
    pub run: Run,
    pub provider: P,
    pub shell: S,
    pub shape: Shape,
    /// The mode and its approvals; `None` runs every command.
    pub gate: Option<Gate>,
}

impl<P: Provider, S: ShellSide> Harness<P, S> {
    /// Drive it, until it stops.
    pub async fn run(
        self,
        reporter: &Reporter,
        control: mpsc::UnboundedReceiver<Control>,
        updates: &mpsc::UnboundedSender<Update>,
    ) {
        drive(
            self.run,
            self.provider,
            self.shell,
            self.shape,
            self.gate,
            reporter,
            control,
            updates,
        )
        .await;
    }
}

/// The first thing a fresh agent is told, and the conversation it starts.
///
/// A task is required: `artm-provider`'s `Conversation` starts with the
/// person's message because the API requires a user message first, and a run
/// with no objective is not a run.
pub fn conversation(
    task: &str,
    shape: Shape,
    budget: artm_shell::Budget,
) -> artm_provider::Conversation {
    artm_provider::Conversation::new(
        artm_provider::SystemPrompt::harness(shape.tools, Shape::brief(budget)),
        task,
    )
}

/// Build a run from settings somebody has already resolved.
///
/// The settings are passed in rather than built here because the assembly
/// needs them first — `plan_shell` is written from the same `RunSettings` —
/// and two derivations of one configuration are two things that can drift.
#[must_use]
pub fn run_for(
    id: artm_core::RunId,
    settings: artm_run::RunSettings,
    task: &str,
    shape: Shape,
) -> Run {
    let budget = settings.budget;
    Run::new(id, settings, conversation(task, shape, budget), Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;
    use artm_provider::{Model, Recording, ReplayProvider};
    use artm_shell::{InterruptLevel, TurnOutcome, TurnRequest, TurnText};
    use serde_json::{Value, json};
    use std::time::Duration;

    /// A shell that runs nothing and says it finished, so a whole conversation
    /// happens with no pty, no network and no money.
    #[derive(Debug, Default)]
    struct StubShell {
        dispatched: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        interrupts: std::rc::Rc<std::cell::RefCell<Vec<InterruptLevel>>>,
        output: String,
    }

    impl ShellSide for StubShell {
        fn is_ready(&self) -> bool {
            true
        }

        fn dispatch<'a>(
            &'a mut self,
            req: &'a TurnRequest,
            _deadline: Option<Duration>,
            _ceiling: InterruptLevel,
        ) -> artm_run::DispatchFuture<'a> {
            Box::pin(async move {
                if let artm_shell::TurnIntent::Command { command, .. } = &req.intent {
                    self.dispatched.borrow_mut().push(command.clone());
                }
                let mut text = TurnText::empty(80);
                text.body = self.output.clone();
                Ok(TurnOutcome::Finished { exit: 0, text, wall: Duration::from_secs(1) })
            })
        }

        fn interrupt(&mut self, ceiling: InterruptLevel) -> artm_core::Result<()> {
            self.interrupts.borrow_mut().push(ceiling);
            Ok(())
        }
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
            { "type": "tool_use", "id": "toolu_1", "name": "bash",
              "input": { "command": command } }
        ]))
    }

    fn asks(question: &str) -> Recording {
        body(json!([
            { "type": "tool_use", "id": "toolu_2", "name": "ask_user",
              "input": { "question": question } }
        ]))
    }

    fn finishes(summary: &str) -> Recording {
        body(json!([
            { "type": "tool_use", "id": "toolu_3", "name": "finish",
              "input": { "summary": summary } }
        ]))
    }

    /// Drive a scripted agent and collect everything it said.
    ///
    /// `pre` is sent before the loop starts, which is how a test reaches the
    /// one case a reaction cannot: a message typed while the agent is working.
    /// `answers` stands in for a person at the keyboard: each question gets the
    /// next one, and anything that ends the run ends the test.
    fn transcript(
        script: Vec<Recording>,
        pre: Vec<Control>,
        answers: Vec<&'static str>,
    ) -> Vec<Update> {
        gated(script, pre, answers, None).0
    }

    /// [`transcript`], with a gate: the mode in force, and the yes or no given
    /// to each command it stops. Also returns what actually reached the shell.
    fn gated(
        script: Vec<Recording>,
        pre: Vec<Control>,
        answers: Vec<&'static str>,
        gate: Option<(crate::mode::Mode, Vec<bool>)>,
    ) -> (Vec<Update>, Vec<String>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let cfg = artm_config::Config::default();
            let shape = Shape::default();
            let settings = artm_run::RunSettings::from_config(&cfg);
            let run = run_for(artm_core::RunId::from_parts(1, 1), settings, "fix the build", shape);
            let provider = ReplayProvider::new(Model::Opus55, script);
            let shell = StubShell { output: "ok".to_owned(), ..StubShell::default() };
            let dispatched = shell.dispatched.clone();
            let (approve_tx, approvals) = mpsc::unbounded_channel();
            let (gate, mut yes_no) = match gate {
                Some((mode, yes_no)) => (
                    Some(Gate { mode: crate::mode::Shared::new(mode), approvals }),
                    yes_no.into_iter(),
                ),
                None => (None, Vec::new().into_iter()),
            };

            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            let (up_tx, mut up_rx) = mpsc::unbounded_channel();
            for c in pre {
                ctl_tx.send(c).expect("the loop is listening");
            }

            let harness = Harness { run, provider, shell, shape, gate };
            let task = tokio::task::spawn_local(async move {
                harness.run(&Reporter::detached(), ctl_rx, &up_tx).await;
            });

            let mut answers = answers.into_iter();
            let mut out = Vec::new();
            while let Some(u) = up_rx.recv().await {
                if matches!(u, Update::Approve(_)) {
                    let _ = approve_tx.send(yes_no.next().unwrap_or(false));
                }
                let reply = match &u {
                    Update::Entry(Entry::Asked { .. }) => Some(
                        answers.next().map_or(Control::Stop, |a| Control::Answer(a.to_owned())),
                    ),
                    Update::Entry(Entry::Done { .. } | Entry::Stopped { .. })
                    | Update::Failed(_) => Some(Control::Stop),
                    _ => None,
                };
                let ended = matches!(u, Update::Ended);
                out.push(u);
                if let Some(c) = reply {
                    // A closed channel means the loop has already stopped,
                    // which is not a failure of the test.
                    let _ = ctl_tx.send(c);
                }
                if ended {
                    break;
                }
            }
            drop(ctl_tx);
            task.await.expect("the loop must not panic");
            let ran = dispatched.borrow().clone();
            (out, ran)
        })
    }

    /// In ask mode a command waits for a yes; a no never reaches the shell,
    /// and the model is told it was a person's decision.
    #[test]
    fn ask_mode_runs_what_is_approved_and_nothing_that_is_not() {
        let script = vec![
            says_and_runs("First.", "rm -rf target"),
            says_and_runs("Then.", "cargo build"),
            finishes("built"),
        ];
        let (updates, ran) =
            gated(script, vec![], vec![], Some((crate::mode::Mode::Ask, vec![false, true])));
        let asked: Vec<&String> = updates
            .iter()
            .filter_map(|u| match u {
                Update::Approve(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(asked, ["rm -rf target", "cargo build"], "both were put to the person");
        assert_eq!(ran, ["cargo build"], "only the approved one ran");
        let declined = entries(&updates).into_iter().find_map(|e| match e {
            Entry::Ran { command, outcome, .. } if command == "rm -rf target" => Some(outcome),
            _ => None,
        });
        assert!(
            declined.as_deref().is_some_and(|o| o.contains("declined")),
            "the model was told: {declined:?}"
        );
    }

    /// A gate that answers no forever stops the run at the ceiling, rather
    /// than paying for a model call per decline until `MAX_STEPS`.
    #[test]
    fn declining_command_after_command_stops_the_run_at_the_ceiling() {
        let script: Vec<Recording> =
            (0..20).map(|i| says_and_runs("Trying.", &format!("attempt {i}"))).collect();
        let (updates, ran) =
            gated(script, vec![], vec![], Some((crate::mode::Mode::Ask, vec![false; 20])));
        let asked = updates.iter().filter(|u| matches!(u, Update::Approve(_))).count();
        assert_eq!(asked, DECLINE_CEILING as usize, "one model call per decline, and no more");
        assert!(ran.is_empty());
        assert!(
            updates.iter().any(|u| matches!(u, Update::Failed(why) if why.contains("declined"))),
            "and the person is told why: {updates:?}"
        );
    }

    /// A command that runs resets the count: the ceiling is for declines in a
    /// row, not for a person who says no now and then.
    #[test]
    fn a_command_that_runs_resets_the_decline_count() {
        let mut script: Vec<Recording> =
            (0..6).map(|i| says_and_runs("Trying.", &format!("attempt {i}"))).collect();
        script.push(finishes("done"));
        let answers = vec![false, false, false, true, false, false];
        let (updates, ran) = gated(script, vec![], vec![], Some((crate::mode::Mode::Ask, answers)));
        assert_eq!(ran, ["attempt 3"]);
        assert!(!updates.iter().any(|u| matches!(u, Update::Failed(_))), "{updates:?}");
    }

    /// `/stop` ends the run: no further model call, the state is `Killed`,
    /// and the loop stays for a new conversation rather than ending.
    #[test]
    fn stop_ends_the_run_and_takes_no_further_turn() {
        let script = vec![
            says_and_runs("First.", "cargo build"),
            says_and_runs("Then.", "cargo test"),
            finishes("done"),
        ];
        let pre = vec![Control::Command(crate::command::Command::Stop, String::new())];
        // The test harness answers nothing more once the run is over, so a
        // `Stop` after a moment is what ends the test, not the run.
        let updates = transcript_then_stop(script, pre);
        let ran: Vec<Entry> =
            entries(&updates).into_iter().filter(|e| matches!(e, Entry::Ran { .. })).collect();
        // Queued before the loop starts, it is read where a mid-turn control
        // is -- before the next model call is paid for -- so not even one
        // command runs.
        assert!(ran.is_empty(), "no turn after a /stop: {ran:?}");
        assert!(
            updates.iter().any(|u| matches!(u, Update::State(TaskState::Killed))),
            "and the run is announced as stopped: {updates:?}"
        );
        assert!(
            entries(&updates)
                .iter()
                .any(|e| matches!(e, Entry::Note { text } if text.starts_with("stopped."))),
            "{updates:?}"
        );
    }

    /// A line typed at a run that is over is answered with the ways on: a new
    /// conversation here, or leaving.
    #[test]
    fn a_line_typed_at_a_run_that_is_over_names_the_way_on() {
        let pre = vec![
            Control::Command(crate::command::Command::Stop, String::new()),
            Control::Answer("and now this".to_owned()),
        ];
        let updates = transcript_then_stop(vec![finishes("unused")], pre);
        let over = entries(&updates).into_iter().find_map(|e| match e {
            Entry::Note { text } if text.starts_with("this run is over") => Some(text),
            _ => None,
        });
        let over = over.expect("the line is answered");
        assert!(over.contains("/clear"), "{over}");
        assert!(over.contains("/quit"), "{over}");
    }

    /// Drive a script with `pre` already queued, and stop the loop once the run
    /// reaches a terminal state.
    fn transcript_then_stop(script: Vec<Recording>, pre: Vec<Control>) -> Vec<Update> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let cfg = artm_config::Config::default();
            let shape = Shape::default();
            let settings = artm_run::RunSettings::from_config(&cfg);
            let run = run_for(artm_core::RunId::from_parts(1, 1), settings, "fix the build", shape);
            let provider = ReplayProvider::new(Model::Opus55, script);
            let shell = StubShell { output: "ok".to_owned(), ..StubShell::default() };
            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            let (up_tx, mut up_rx) = mpsc::unbounded_channel();
            for c in pre {
                ctl_tx.send(c).expect("the loop is listening");
            }
            let harness = Harness { run, provider, shell, shape, gate: None };
            let task = tokio::task::spawn_local(async move {
                harness.run(&Reporter::detached(), ctl_rx, &up_tx).await;
            });
            let mut out = Vec::new();
            while let Some(u) = up_rx.recv().await {
                let over = matches!(&u, Update::State(s) if s.is_terminal());
                let ended = matches!(u, Update::Ended);
                out.push(u);
                if over {
                    let _ = ctl_tx.send(Control::Stop);
                }
                if ended {
                    break;
                }
            }
            drop(ctl_tx);
            task.await.expect("the loop must not panic");
            out
        })
    }

    /// Auto never asks.
    #[test]
    fn auto_mode_asks_nothing() {
        let script = vec![says_and_runs("Building.", "cargo build"), finishes("built")];
        let (updates, ran) = gated(script, vec![], vec![], Some((crate::mode::Mode::Auto, vec![])));
        assert!(!updates.iter().any(|u| matches!(u, Update::Approve(_))));
        assert_eq!(ran, ["cargo build"]);
    }

    fn entries(updates: &[Update]) -> Vec<Entry> {
        updates
            .iter()
            .filter_map(|u| match u {
                Update::Entry(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    /// The running command is announced before it runs and withdrawn after it
    /// ends, around each command and not once around the run.
    ///
    /// This is the fact the transcript cannot carry: an `Entry::Ran` is
    /// written when the command has already finished, so a pane fed only
    /// entries could never say what is running.
    #[test]
    fn a_running_command_is_announced_before_it_runs_and_after_it_ends() {
        let updates = transcript(
            vec![
                says_and_runs("Running the tests.", "cargo test"),
                says_and_runs("Committing.", "git commit -am fix"),
                finishes("committed on artm/fix-1"),
            ],
            vec![],
            vec![],
        );

        // Interleaving, not just presence: each `Ran` is preceded by the
        // command being announced and followed by it being withdrawn.
        let shape: Vec<String> = updates
            .iter()
            .filter_map(|u| match u {
                Update::Running(Some(command)) => Some(command.clone()),
                Update::Running(None) => Some("--".to_owned()),
                Update::Entry(Entry::Ran { .. }) => Some("ran".to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(
            shape,
            vec!["cargo test", "--", "ran", "git commit -am fix", "--", "ran"],
            "the pane is told the command itself, not that something is running: {updates:#?}"
        );
    }

    /// A turn that asked or finished never claims the shell: there is no
    /// command, so there is nothing to announce.
    #[test]
    fn a_question_announces_no_command() {
        let updates = transcript(vec![asks("Which branch?")], vec![], vec![]);
        assert!(
            !updates.iter().any(|u| matches!(u, Update::Running(Some(_)))),
            "nothing ran: {updates:#?}"
        );
    }

    /// The shape of a conversation: prose, a command and its output, a
    /// question, an answer, and an end.
    #[test]
    fn a_whole_conversation_arrives_as_a_transcript() {
        let updates = transcript(
            vec![
                says_and_runs("Running the tests.", "cargo test"),
                asks("May I commit it?"),
                says_and_runs("Committing.", "git commit -am fix"),
                finishes("committed on artm/fix-1"),
            ],
            vec![],
            vec!["yes"],
        );
        let entries = entries(&updates);
        let shape: Vec<&str> = entries
            .iter()
            .map(|e| match e {
                Entry::Said { .. } => "said",
                Entry::Ran { .. } => "ran",
                Entry::Asked { .. } => "asked",
                Entry::You { .. } => "you",
                Entry::Done { .. } => "done",
                Entry::Stopped { .. } => "stopped",
                Entry::Note { .. } => "note",
            })
            .collect();
        assert_eq!(
            shape,
            vec!["said", "ran", "asked", "you", "said", "ran", "done"],
            "{entries:#?}"
        );
        assert!(
            matches!(updates.last(), Some(Update::Ended)),
            "the loop must say when it is over: {:?}",
            updates.last()
        );
    }

    /// The states a status row and a multiplexer both read, in order, with no
    /// repeats: a report is a transition.
    #[test]
    fn the_state_is_announced_once_per_change() {
        let updates =
            transcript(vec![says_and_runs("Looking.", "ls"), asks("Which one?")], vec![], vec![]);
        let states: Vec<TaskState> = updates
            .iter()
            .filter_map(|u| match u {
                Update::State(s) => Some(*s),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            vec![TaskState::Starting, TaskState::Working, TaskState::AwaitingInput],
            "a fresh run announces that it is starting before it has spent anything: {states:?}"
        );
    }

    /// A question stops the loop dead until a person answers, which is the one
    /// place in artm where nothing is spent while waiting.
    #[test]
    fn a_question_waits_for_a_person_and_the_answer_is_in_the_transcript() {
        let updates = transcript(vec![asks("May I force-push?")], vec![], vec![]);
        let entries = entries(&updates);
        assert!(
            matches!(entries.last(), Some(Entry::Asked { question }) if question.contains("force-push")),
            "{entries:?}"
        );
        // The control channel was dropped, so the loop ended rather than
        // spinning: a closed interface is a stopped agent.
        assert!(matches!(updates.last(), Some(Update::Ended)));
    }

    /// Typing while the agent is working is said rather than swallowed: a
    /// keystroke that disappears is indistinguishable from one artm never got.
    #[test]
    fn a_message_sent_mid_turn_is_refused_out_loud() {
        let updates = transcript(
            vec![says_and_runs("Working.", "sleep 1"), finishes("done")],
            vec![Control::Answer("are you there?".to_owned())],
            vec![],
        );
        let notes: Vec<String> = entries(&updates)
            .into_iter()
            .filter_map(|e| match e {
                Entry::Note { text } => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            notes.iter().any(|n| n.contains("not sent") && n.contains("are you there?")),
            "{notes:?}"
        );
    }

    /// The tokens a turn used are reported as they are used, from the
    /// provider's own ledger rather than from an estimate here.
    #[test]
    fn what_a_turn_used_comes_from_the_providers_ledger() {
        let updates = transcript(vec![finishes("nothing to do")], vec![], vec![]);
        let used: Vec<Tokens> = updates
            .iter()
            .filter_map(|u| match u {
                Update::Tokens(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert_eq!(used.len(), 1, "one per turn: {used:?}");
        assert_eq!(used[0].turns, 1);
        assert!(used[0].input > 0 || used[0].output > 0, "{used:?}");
    }

    /// A step's entries are the model's prose first, then what it did, because
    /// that is the order it wrote them in.
    #[test]
    fn prose_comes_before_the_command_it_explains() {
        let step = Step::Continued {
            state: TaskState::Working,
            report: TurnReport {
                said: Some("Checking the build.".to_owned()),
                command: Some("cargo build".to_owned()),
                outcome: Some("[exit 0]".to_owned()),
                failed: false,
            },
        };
        match entries_for(&step).as_slice() {
            [Entry::Said { text }, Entry::Ran { command, .. }] => {
                assert_eq!(text, "Checking the build.");
                assert_eq!(command, "cargo build");
            }
            other => panic!("{other:?}"),
        }
    }

    /// An empty narration is not an empty bubble.
    #[test]
    fn a_turn_that_said_nothing_adds_no_line_for_it() {
        let step = Step::Continued {
            state: TaskState::Working,
            report: TurnReport {
                said: Some("   ".to_owned()),
                command: Some("ls".to_owned()),
                ..TurnReport::default()
            },
        };
        assert_eq!(entries_for(&step).len(), 1, "{:?}", entries_for(&step));
    }

    /// A turn that ends in plain text is its own question: the sentence is
    /// drawn once, as the question, and not again as prose above it.
    #[test]
    fn a_question_is_not_also_drawn_as_the_prose_it_came_from() {
        let text = "Green. Shall I commit this?";
        let step = Step::Suspended {
            question: text.to_owned(),
            report: TurnReport { said: Some(format!("{text}\n")), ..TurnReport::default() },
        };
        match entries_for(&step).as_slice() {
            [Entry::Asked { question }] => assert_eq!(question, text),
            other => panic!("{other:?}"),
        }
        // Prose that says something the question does not is kept.
        let step = Step::Suspended {
            question: "Commit it?".to_owned(),
            report: TurnReport {
                said: Some("Both links fixed.".to_owned()),
                ..TurnReport::default()
            },
        };
        assert_eq!(entries_for(&step).len(), 2, "{:?}", entries_for(&step));
    }
}
