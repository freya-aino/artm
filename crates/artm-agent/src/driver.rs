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
//! turns**: once a turn ends, the loop reads *everything* queued while it was in
//! flight before it spends another model call -- not one control per turn, which
//! let a `/stop` arrive a whole paid turn late. A stop is acted on first,
//! whatever was queued ahead of it. This is a real limitation and it is not the
//! one it looks like — a command that runs away is stopped by the turn deadline
//! and the interrupt ladder *inside* `artm-shell`, which owns the pty and is the
//! only thing that can; what waits is artm's own idea of "stop asking the
//! model". The alternative is sharing the shell between the loop and the
//! interface, and two owners of one pty is the failure `artm-shell`'s lease
//! exists to prevent.
//!
//! **`^C` pauses.** A `^C` typed while a turn is in flight takes effect when
//! that turn ends, and what it does then is stop asking the model: the run
//! waits, as a run waits on a question, until the person types. What they type
//! is added to the conversation and the run carries on from there; `/stop`
//! ends it instead. By then the shell is idle, so it is not sent a `SIGINT` --
//! that used to interrupt nothing and then take the next turn anyway.
//!
//! **A message typed while the agent is working answers nothing.** It was
//! typed before the turn's outcome was on the screen, so it cannot be an answer
//! to a question that turn asked: it is dropped, said so in the transcript with
//! its text, and the person sends it again if it still applies. Holding it as
//! the answer to the next question is exactly how a stale "yes" used to answer
//! a question nobody had read. The one exception is a message typed *after* a
//! `/clear` in the same batch, which is the new objective `/clear` asked for.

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
    ///
    /// `tripped` is set when a tripwire ([`crate::tripwire`]) is what made it
    /// ask: the interface then takes only an explicit `y`, never `Enter`.
    Approve { command: String, tripped: bool },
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
                    let _ = updates.send(Update::Approve {
                        command: command.clone(),
                        tripped: !tripwires.is_empty(),
                    });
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
    let mut talk = Talk::default();
    for step in 0..MAX_STEPS {
        let first = step == 0;
        // What was typed while the last turn was in flight, all of it, before
        // anything else -- see the module doc. Not on the first pass when the
        // run is already waiting on a person (a resumed run's question): what
        // was typed then was typed at a question on the screen, and is its
        // answer.
        if (!first || !talk.waiting(&run))
            && !drain(
                &mut control,
                &mut run,
                &mut shell,
                &provider,
                updates,
                reporter,
                &mut announced,
                &mut talk,
                &wrap,
            )
        {
            return;
        }
        // Waiting on a person: the one state where nothing is spent and the
        // loop blocks outright. A run that has finished is here too, because
        // `Finished` is not terminal — answering it puts it back to work. So
        // is a run `^C` paused.
        while talk.waiting(&run) {
            if talk.paused {
                announce(
                    updates,
                    reporter,
                    &mut announced,
                    TaskState::AwaitingInput,
                    Some(PAUSED.to_owned()),
                );
            } else {
                announce(updates, reporter, &mut announced, run.state(), question_of(&run));
            }
            match control.recv().await {
                Some(Control::Answer(text)) => {
                    take_answer(text, &mut run, &provider, updates, &mut talk, &wrap);
                }
                Some(Control::Interrupt) => {
                    let text = if talk.paused {
                        "already paused - type to carry on, or /stop to end the run"
                    } else {
                        "nothing is running to interrupt"
                    };
                    say(updates, Update::Entry(Entry::Note { text: text.to_owned() }));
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
                    &mut talk,
                ),
                Some(Control::Stop) | None => {
                    say(updates, Update::Ended);
                    return;
                }
            }
        }

        announce(updates, reporter, &mut announced, run.state(), None);
        // Recorded before the turn opens, which is the only moment the
        // conversation is in a shape `/retry` can rewind to: it ends on a user
        // message, and nothing of this turn has been appended yet.
        talk.before_last_turn = Some(run.conversation_len());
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
        // For the multiplexer too, which shows it on its dashboard: noted
        // here and sent with the next state report, never on its own.
        reporter.set_tokens(artm_proto::TokenCount {
            input: ledger.usage.prompt_tokens(),
            cached: ledger.usage.cache_read_input_tokens,
            output: ledger.usage.output_tokens,
        });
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

/// What a paused run tells the multiplexer it is waiting on.
const PAUSED: &str = "paused by ^C - type to carry on, or /stop to end the run";

/// The loop's facts about the conversation with the person, as opposed to the
/// run's facts about itself.
#[derive(Debug, Default)]
struct Talk {
    /// `/clear` has been asked for and the next message typed is the new
    /// objective. Held here rather than in `Run` because it is a fact about the
    /// *conversation with the person*, not about the run: the run still has
    /// its identity, its budget and its shell.
    awaiting_new_task: bool,
    /// Where the conversation stood before the last turn opened, so `/retry`
    /// can rewind to exactly there. `None` until a turn has been taken, and
    /// again after `/clear` -- a rewind point in the old conversation is not
    /// one in the new.
    before_last_turn: Option<usize>,
    /// `^C` stopped the model being asked: nothing is spent until the person
    /// types.
    paused: bool,
}

impl Talk {
    /// Whether the loop is waiting on a person rather than taking a turn.
    fn waiting(&self, run: &Run) -> bool {
        run.is_suspended() || run.state().is_terminal() || self.awaiting_new_task || self.paused
    }
}

/// Read everything queued on the control channel and act on it, a stop first.
///
/// Returns `false` when the loop is over: a `Stop`, or an interface that has
/// gone. Called once a turn has ended, so everything in the queue was sent
/// while the turn was in flight -- which is what decides what a message means
/// (see the module doc).
#[allow(clippy::too_many_arguments)]
fn drain<P: Provider, S: ShellSide>(
    control: &mut mpsc::UnboundedReceiver<Control>,
    run: &mut Run,
    shell: &mut S,
    provider: &P,
    updates: &mpsc::UnboundedSender<Update>,
    reporter: &Reporter,
    announced: &mut Option<TaskState>,
    talk: &mut Talk,
    wrap: &dyn Fn(&str) -> String,
) -> bool {
    let mut queued = Vec::new();
    let mut gone = false;
    loop {
        match control.try_recv() {
            Ok(c) => queued.push(c),
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                gone = true;
                break;
            }
        }
    }
    // A stop is a stop wherever it is in the queue: what was typed ahead of
    // it is not worth a turn the person has already said not to take.
    if queued.contains(&Control::Stop) {
        if !run.state().is_terminal() {
            let _ = shell.interrupt(artm_shell::InterruptLevel::Kill);
            run.kill("you stopped this agent");
            announce(updates, reporter, announced, run.state(), None);
        }
        say(updates, Update::Ended);
        return false;
    }
    if gone {
        say(updates, Update::Ended);
        return false;
    }
    // `/stop` too ends the run before anything else in the queue is read, so a
    // message typed ahead of it is not mistaken for one the run was waiting on.
    let stop = crate::command::Command::Stop;
    if let Some(at) = queued.iter().position(|c| matches!(c, Control::Command(c, _) if *c == stop))
    {
        let first = queued.remove(at);
        queued.insert(0, first);
    }
    for c in queued {
        match c {
            Control::Answer(text) => {
                if talk.awaiting_new_task || run.state().is_terminal() {
                    // Typed after a `/clear` in the same batch, it is the new
                    // objective; at a run that is over, it is told the ways on.
                    // Both are what the waiting loop would do with it.
                    take_answer(text, run, provider, updates, talk, wrap);
                } else {
                    // Typed while the agent was working: whatever the turn
                    // ended on, this was not written in answer to it.
                    say(
                        updates,
                        Update::Entry(Entry::Note {
                            text: format!(
                                "not sent — the agent was working, not waiting, so this \
                                 answers nothing; send it again if it still applies: {text:?}"
                            ),
                        }),
                    );
                }
            }
            Control::Interrupt => {
                if talk.waiting(run) {
                    // Already waiting on the person: nothing more to stop.
                    continue;
                }
                talk.paused = true;
                say(
                    updates,
                    Update::Entry(Entry::Note {
                        text: "paused: the turn in flight has ended and the model will not be \
                               asked again until you type. What you type is added to the \
                               conversation and the agent carries on; /stop ends the run"
                            .to_owned(),
                    }),
                );
            }
            Control::Command(command, argument) => run_command(
                &command, &argument, run, shell, provider, updates, reporter, announced, talk,
            ),
            Control::Stop => unreachable!("handled above"),
        }
    }
    true
}

/// What a message typed at a waiting run does.
fn take_answer<P: Provider>(
    text: String,
    run: &mut Run,
    provider: &P,
    updates: &mpsc::UnboundedSender<Update>,
    talk: &mut Talk,
    wrap: &dyn Fn(&str) -> String,
) {
    // A cleared conversation has no objective, and the first message typed is
    // it -- the same idiom the agent starts with, which is why it needs no
    // explaining the second time.
    if talk.awaiting_new_task {
        say(updates, Update::Entry(Entry::You { text: text.clone() }));
        let conversation = Conversation::new(run.conversation().system().clone(), wrap(&text));
        match run.restart(conversation, provider.model(), Instant::now()) {
            Ok(()) => {
                talk.awaiting_new_task = false;
                talk.before_last_turn = None;
                talk.paused = false;
            }
            Err(e) => say(
                updates,
                Update::Entry(Entry::Note {
                    text: format!("the conversation was not replaced: {e}"),
                }),
            ),
        }
        return;
    }
    if run.state().is_terminal() {
        say(
            updates,
            // The ways on, named: this note used to say "start another agent"
            // and never how to leave, to a person in a pane where nothing they
            // typed would do anything any more.
            Update::Entry(Entry::Note {
                text: "this run is over - `/clear` starts a new conversation in this pane; \
                       `/quit` (or ^D on an empty line) ends this agent"
                    .to_owned(),
            }),
        );
        return;
    }
    say(updates, Update::Entry(Entry::You { text: text.clone() }));
    if talk.paused && !run.is_suspended() {
        match carry_on(run, wrap(&text), provider.model()) {
            Ok(()) => talk.paused = false,
            Err(e) => say(
                updates,
                Update::Entry(Entry::Note { text: format!("the agent could not carry on: {e}") }),
            ),
        }
        return;
    }
    talk.paused = false;
    if let Err(e) = run.answer(wrap(&text), Instant::now()) {
        say(updates, Update::Entry(Entry::Note { text: e.to_string() }));
    }
}

/// Carry a paused run on with what the person typed.
///
/// A paused run is mid-conversation rather than at a question, so there is no
/// tool call for the message to answer: it ends on the user message that
/// carried the last turn's tool results, and a second user message after it
/// is a 400. So the text joins *that* message -- the last one, which nothing
/// has been sent after, so no signed block is invalidated -- and the run
/// carries on from the conversation that makes.
fn carry_on(run: &mut Run, text: String, model: artm_provider::Model) -> artm_core::Result<()> {
    use artm_provider::{Message, Role};
    let conversation = run.conversation();
    let mut messages = conversation.messages().to_vec();
    match messages.last_mut() {
        Some(last) if last.role == Role::User => {
            last.content.extend(Message::user_text(text).content);
        }
        _ => messages.push(Message::user_text(text)),
    }
    let next = Conversation::restore(conversation.system().clone(), messages)
        .map_err(artm_core::Error::Protocol)?;
    run.restart(next, model, Instant::now())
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
        Step::Suspended { question, options, .. } => {
            out.push(Entry::Asked { question: question.clone(), options: options.clone() });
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
    // Off this thread: the loop shares it with the keyboard, and a daemon that
    // is slow to answer must not be a chat that is slow to type into. The
    // multiplexer not hearing about this agent is not the agent's problem, and
    // it is certainly not the user's: it is said in the transcript, and the run
    // carries on.
    let updates = updates.clone();
    reporter.report_later(report_for(state, note), move |e| {
        say(
            &updates,
            Update::Entry(Entry::Note {
                text: format!("could not tell artm what this agent is doing: {e}"),
            }),
        );
    });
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
    talk: &mut Talk,
) {
    use crate::command::Command;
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
                talk.paused = false;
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
            if talk.awaiting_new_task {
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
                talk.awaiting_new_task = true;
                talk.paused = false;
                // The rewind point was in the conversation just put aside, and
                // a `/retry` that reached back into it would bring the old
                // conversation back under the new objective's name.
                talk.before_last_turn = None;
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
        // Nothing to retry until the new conversation has had a turn; said
        // rather than reaching back into the one `/clear` put aside.
        Command::Retry if talk.awaiting_new_task => say(
            updates,
            Update::Entry(Entry::Note {
                text: "this conversation was cleared and has no turn to take again yet - type \
                       what this agent should do"
                    .to_owned(),
            }),
        ),
        Command::Retry => match talk.before_last_turn.and_then(|len| {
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
                    talk.before_last_turn = None;
                    talk.paused = false;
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
        // More turns for a run its turn ceiling stopped, here, rather than
        // `/quit`, an edit to the configuration and a new agent that has lost
        // the transcript. The loop goes round again on its own: a run back at
        // `Working` is not one it waits on.
        Command::Continue => {
            let text = match parse_grant(argument) {
                Err(why) => why,
                Ok(more) => match run.grant_turns(more, Instant::now()) {
                    Ok(ceiling) => {
                        talk.paused = false;
                        format!(
                            "{more} more turn{} - carrying on. run.max_turns is {ceiling} for \
                             this run; the configuration is unchanged",
                            if more == 1 { "" } else { "s" }
                        )
                    }
                    Err(why) => format!("{why}. `/clear` starts a new conversation here"),
                },
            };
            say(updates, Update::Entry(Entry::Note { text }));
        }
        // Answered in the interface; forwarded here only if the split ever
        // moves, and harmless to ignore.
        _ => {}
    }
    announce(updates, reporter, announced, run.state(), question_of(run));
}

/// How many turns `/continue` grants when it is not told.
pub const CONTINUE_TURNS: u32 = 20;

/// The most one `/continue` grants: a guard against a slipped key, not a
/// policy -- a person who wants more can say so twice.
const CONTINUE_MOST: u32 = 1_000;

/// `/continue`'s argument: nothing for [`CONTINUE_TURNS`], or a count.
fn parse_grant(argument: &str) -> Result<u32, String> {
    let argument = argument.trim();
    if argument.is_empty() {
        return Ok(CONTINUE_TURNS);
    }
    match argument.parse::<u32>() {
        Ok(n @ 1..=CONTINUE_MOST) => Ok(n),
        _ => Err(format!(
            "`/continue` takes a number of turns from 1 to {CONTINUE_MOST}, or nothing for \
             {CONTINUE_TURNS}: not {argument:?}"
        )),
    }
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
                if matches!(u, Update::Approve { .. }) {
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
                Update::Approve { command, .. } => Some(command),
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
        let asked = updates.iter().filter(|u| matches!(u, Update::Approve { .. })).count();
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

    /// A shell that, while its command "runs", has the person type: each
    /// dispatch sends the next batch of controls, which is the one way to put
    /// a control on the channel *while a turn is in flight*.
    #[derive(Debug)]
    struct TypingShell {
        inner: StubShell,
        ctl: mpsc::UnboundedSender<Control>,
        typed: std::collections::VecDeque<Vec<Control>>,
    }

    impl ShellSide for TypingShell {
        fn is_ready(&self) -> bool {
            true
        }

        fn dispatch<'a>(
            &'a mut self,
            req: &'a TurnRequest,
            deadline: Option<Duration>,
            ceiling: InterruptLevel,
        ) -> artm_run::DispatchFuture<'a> {
            for c in self.typed.pop_front().unwrap_or_default() {
                let _ = self.ctl.send(c);
            }
            self.inner.dispatch(req, deadline, ceiling)
        }

        fn interrupt(&mut self, ceiling: InterruptLevel) -> artm_core::Result<()> {
            self.inner.interrupt(ceiling)
        }
    }

    /// What [`scripted`] saw: every update, what reached the shell, and every
    /// interrupt the shell was sent.
    type Seen = (Vec<Update>, Vec<String>, Vec<InterruptLevel>);

    /// Drive a script with `typed[i]` sent while the i-th command runs, and
    /// `react` standing in for the person: whatever it returns for an update
    /// is sent back. The test ends when the loop does.
    fn scripted(
        script: Vec<Recording>,
        typed: Vec<Vec<Control>>,
        react: impl FnMut(&Update) -> Option<Control> + 'static,
    ) -> Seen {
        let cfg = artm_config::Config::default();
        scripted_with(artm_run::RunSettings::from_config(&cfg), script, typed, react)
    }

    /// [`scripted`], with the run's settings given -- its ceilings, say.
    fn scripted_with(
        settings: artm_run::RunSettings,
        script: Vec<Recording>,
        typed: Vec<Vec<Control>>,
        mut react: impl FnMut(&Update) -> Option<Control> + 'static,
    ) -> Seen {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime");
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let shape = Shape::default();
            let run = run_for(artm_core::RunId::from_parts(1, 1), settings, "fix the build", shape);
            let provider = ReplayProvider::new(Model::Opus55, script);
            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            let inner = StubShell { output: "ok".to_owned(), ..StubShell::default() };
            let dispatched = inner.dispatched.clone();
            let interrupts = inner.interrupts.clone();
            let shell = TypingShell { inner, ctl: ctl_tx.clone(), typed: typed.into() };
            let (up_tx, mut up_rx) = mpsc::unbounded_channel();
            let harness = Harness { run, provider, shell, shape, gate: None };
            let task = tokio::task::spawn_local(async move {
                harness.run(&Reporter::detached(), ctl_rx, &up_tx).await;
            });
            let mut out = Vec::new();
            while let Some(u) = up_rx.recv().await {
                if let Some(c) = react(&u) {
                    let _ = ctl_tx.send(c);
                }
                let ended = matches!(u, Update::Ended);
                out.push(u);
                if ended {
                    break;
                }
            }
            drop(ctl_tx);
            task.await.expect("the loop must not panic");
            let ran = dispatched.borrow().clone();
            let ints = interrupts.borrow().clone();
            (out, ran, ints)
        })
    }

    fn notes(updates: &[Update]) -> Vec<String> {
        entries(updates)
            .into_iter()
            .filter_map(|e| match e {
                Entry::Note { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    fn note_is(u: &Update, prefix: &str) -> bool {
        matches!(u, Update::Entry(Entry::Note { text }) if text.starts_with(prefix))
    }

    /// `/continue` at a run its turn ceiling stopped grants the turns and the
    /// loop carries on from where it stopped, in the same conversation, with
    /// no message typed: the model is asked again and finishes.
    #[test]
    fn continue_grants_turns_to_a_run_out_of_them_and_it_carries_on() {
        let mut settings = artm_run::RunSettings::from_config(&artm_config::Config::default());
        settings.limits.max_turns = Some(1);
        let script = vec![says_and_runs("First.", "cargo build"), finishes("built it")];
        let mut granted = false;
        let (updates, ran, _) = scripted_with(settings, script, Vec::new(), move |u| match u {
            Update::State(TaskState::Failed) if !granted => {
                granted = true;
                Some(Control::Command(crate::command::Command::Continue, "2".to_owned()))
            }
            Update::Entry(Entry::Done { .. }) => Some(Control::Stop),
            _ => None,
        });
        assert_eq!(ran, vec!["cargo build"]);
        let said = entries(&updates);
        let stopped = said.iter().position(|e| matches!(e, Entry::Stopped { .. }));
        let done = said.iter().position(|e| matches!(e, Entry::Done { .. }));
        assert!(stopped.is_some() && stopped < done, "stopped, then carried on: {said:#?}");
        assert!(
            notes(&updates).iter().any(|n| n.starts_with("2 more turns - carrying on")),
            "{:?}",
            notes(&updates)
        );
    }

    /// `/continue` at a run that is not out of turns says why and grants
    /// nothing; a count that is not one is refused before anything is asked.
    #[test]
    fn continue_refuses_a_run_that_is_not_out_of_turns() {
        let script = vec![says_and_runs("First.", "cargo build"), finishes("built it")];
        let mut sent = false;
        let (updates, ..) = scripted(script, Vec::new(), move |u| match u {
            Update::Entry(Entry::Done { .. }) if !sent => {
                sent = true;
                Some(Control::Command(crate::command::Command::Continue, String::new()))
            }
            u if note_is(u, "this run has not stopped") => Some(Control::Stop),
            _ => None,
        });
        assert!(
            notes(&updates).iter().any(|n| n.starts_with("this run has not stopped")),
            "{:?}",
            notes(&updates)
        );
        assert_eq!(parse_grant(""), Ok(CONTINUE_TURNS));
        assert_eq!(parse_grant(" 7 "), Ok(7));
        for bad in ["0", "-3", "lots", "1000001"] {
            assert!(parse_grant(bad).is_err(), "{bad}");
        }
    }

    /// Everything queued while a turn was in flight is read before the next
    /// model call, and a stop is acted on first, whatever is ahead of it: a
    /// `/stop` behind a typed message no longer waits a whole paid turn.
    #[test]
    fn a_stop_queued_behind_other_controls_is_acted_on_before_another_turn() {
        let script = vec![
            says_and_runs("First.", "cargo build"),
            says_and_runs("Then.", "cargo test"),
            finishes("done"),
        ];
        let typed = vec![vec![
            Control::Answer("are you there?".to_owned()),
            Control::Command(crate::command::Command::Transcript, String::new()),
            Control::Command(crate::command::Command::Stop, String::new()),
        ]];
        let (updates, ran, _) = scripted(script, typed, |u| {
            matches!(u, Update::State(s) if s.is_terminal()).then_some(Control::Stop)
        });
        assert_eq!(ran, ["cargo build"], "no turn after the /stop: {updates:#?}");
        assert!(updates.iter().any(|u| matches!(u, Update::State(TaskState::Killed))));
        let said = notes(&updates);
        let stopped = said.iter().position(|n| n.starts_with("stopped."));
        // The message typed ahead of the stop is read after it, at a run that
        // is over, and is told so.
        let over = said.iter().position(|n| n.starts_with("this run is over"));
        assert!(stopped.is_some() && stopped < over, "the stop first, then the rest: {said:?}");

        // `Control::Stop` (leaving) likewise, and nothing behind it is read.
        let script = vec![says_and_runs("First.", "cargo build"), finishes("done")];
        let typed = vec![vec![Control::Answer("one".to_owned()), Control::Stop]];
        let (updates, ran, ints) = scripted(script, typed, |_| None);
        assert_eq!(ran, ["cargo build"]);
        assert!(updates.iter().any(|u| matches!(u, Update::State(TaskState::Killed))));
        assert!(!notes(&updates).iter().any(|n| n.contains("one")), "{updates:#?}");
        assert_eq!(ints, [InterruptLevel::Kill]);
        assert!(matches!(updates.last(), Some(Update::Ended)));
    }

    /// A message typed while the agent was working is not the answer to the
    /// question that turn ended on: it is dropped out loud, and the question
    /// waits for an answer typed at it.
    #[test]
    fn a_message_typed_mid_turn_does_not_answer_the_next_question() {
        let script =
            vec![says_and_runs("Looking.", "ls"), asks("Delete the branch?"), finishes("kept it")];
        let typed = vec![vec![Control::Answer("yes".to_owned())]];
        let (updates, _, _) = scripted(script, typed, |u| match u {
            Update::Entry(Entry::Asked { .. }) => Some(Control::Answer("no".to_owned())),
            Update::Entry(Entry::Done { .. }) => Some(Control::Stop),
            _ => None,
        });
        let said: Vec<String> = entries(&updates)
            .into_iter()
            .filter_map(|e| match e {
                Entry::You { text } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(said, ["no"], "the stale yes answered nothing: {updates:#?}");
        assert!(
            notes(&updates).iter().any(|n| n.starts_with("not sent") && n.contains("\"yes\"")),
            "and it was said: {updates:#?}"
        );
    }

    /// `^C` during a turn pauses: when the turn ends, no further model call is
    /// made, the run waits like a run with a question, the idle shell is not
    /// sent a `SIGINT`, and what the person types carries it on.
    #[test]
    fn ctrl_c_mid_turn_pauses_until_the_person_types() {
        let script = vec![
            says_and_runs("First.", "cargo build"),
            says_and_runs("Then.", "cargo test"),
            finishes("done"),
        ];
        let typed = vec![vec![Control::Interrupt]];
        let (updates, ran, ints) = scripted(script, typed, |u| {
            if note_is(u, "paused") {
                return Some(Control::Answer("carry on, but skip the docs".to_owned()));
            }
            matches!(u, Update::Entry(Entry::Done { .. })).then_some(Control::Stop)
        });
        assert_eq!(ran, ["cargo build", "cargo test"], "{updates:#?}");
        assert!(ints.is_empty(), "an idle shell is not interrupted: {ints:?}");
        // The pause sits between the two commands, announced as waiting.
        let order: Vec<&str> = updates
            .iter()
            .filter_map(|u| match u {
                Update::Entry(Entry::Ran { command, .. }) => Some(command.as_str()),
                Update::State(TaskState::AwaitingInput) => Some("waiting"),
                Update::Entry(Entry::You { .. }) => Some("you"),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["cargo build", "waiting", "you", "cargo test"], "{updates:#?}");

        // And `/stop` at the pause ends it with nothing more spent.
        let script = vec![says_and_runs("First.", "cargo build"), finishes("done")];
        let (updates, ran, _) = scripted(script, vec![vec![Control::Interrupt]], |u| {
            if note_is(u, "paused") {
                return Some(Control::Command(crate::command::Command::Stop, String::new()));
            }
            matches!(u, Update::State(s) if s.is_terminal()).then_some(Control::Stop)
        });
        assert_eq!(ran, ["cargo build"]);
        assert!(updates.iter().any(|u| matches!(u, Update::State(TaskState::Killed))));
    }

    /// The carried-on message joins the last user message rather than making
    /// a second one in a row, which the API refuses.
    #[test]
    fn carrying_on_adds_the_message_to_the_last_user_turn() {
        let cfg = artm_config::Config::default();
        let settings = artm_run::RunSettings::from_config(&cfg);
        let mut run = run_for(
            artm_core::RunId::from_parts(1, 1),
            settings,
            "fix the build",
            Shape::default(),
        );
        let before = run.conversation_len();
        carry_on(&mut run, "and the docs".to_owned(), Model::Opus55).expect("carried on");
        assert_eq!(run.conversation_len(), before, "joined, not appended");
        let last = run.conversation().messages().last().expect("a message").clone();
        let text = serde_json::to_string(&last.content).expect("json");
        assert!(text.contains("fix the build") && text.contains("and the docs"), "{text}");
        assert!(run.conversation().validate().is_ok());
    }

    /// `/retry` right after `/clear` is refused rather than rewinding into the
    /// conversation `/clear` put aside.
    #[test]
    fn retry_after_clear_does_not_bring_the_old_conversation_back() {
        let script = vec![says_and_runs("Building.", "cargo build"), finishes("built")];
        let (updates, _, _) = scripted(script, vec![], |u| {
            if matches!(u, Update::Entry(Entry::Done { .. })) {
                return Some(Control::Command(crate::command::Command::Clear, String::new()));
            }
            if note_is(u, "cleared.") {
                return Some(Control::Command(crate::command::Command::Retry, String::new()));
            }
            note_is(u, "this conversation was cleared").then_some(Control::Stop)
        });
        let notes = notes(&updates);
        assert!(notes.iter().any(|n| n.starts_with("this conversation was cleared")), "{notes:?}");
        assert!(!notes.iter().any(|n| n.starts_with("rewound")), "nothing was rewound: {notes:?}");
    }

    /// Auto never asks.
    #[test]
    fn auto_mode_asks_nothing() {
        let script = vec![says_and_runs("Building.", "cargo build"), finishes("built")];
        let (updates, ran) = gated(script, vec![], vec![], Some((crate::mode::Mode::Auto, vec![])));
        assert!(!updates.iter().any(|u| matches!(u, Update::Approve { .. })));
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
            matches!(entries.last(), Some(Entry::Asked { question, .. }) if question.contains("force-push")),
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
            options: Vec::new(),
            report: TurnReport { said: Some(format!("{text}\n")), ..TurnReport::default() },
        };
        match entries_for(&step).as_slice() {
            [Entry::Asked { question, .. }] => assert_eq!(question, text),
            other => panic!("{other:?}"),
        }
        // Prose that says something the question does not is kept.
        let step = Step::Suspended {
            question: "Commit it?".to_owned(),
            options: vec!["Commit".to_owned(), "Not yet".to_owned()],
            report: TurnReport {
                said: Some("Both links fixed.".to_owned()),
                ..TurnReport::default()
            },
        };
        assert_eq!(entries_for(&step).len(), 2, "{:?}", entries_for(&step));
        // And the answers it offered reach the entry the screen draws.
        assert!(matches!(
            entries_for(&step).last(),
            Some(Entry::Asked { options, .. }) if options == &["Commit", "Not yet"]
        ));
    }
}
