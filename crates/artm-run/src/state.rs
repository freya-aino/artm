//! The run state machine: where the pivot's claim gets paid off.
//!
//! artm used to read a pane of bytes and guess whether the agent inside it was
//! waiting for you. Twenty-four screen rules, a priority order, a debounce
//! window and a flap guard, all approximating one question. The answer is now a
//! field, and this module is the one place that turns it into a
//! [`TaskState`]: [`Run::record_decision`] copies
//! [`artm_provider::Decision::task_state`] and copies nothing else. There is no
//! rule here that reads output, no timer that promotes a state, and no
//! heuristic. `AwaitingInput` is set because the model called `ask_user`.
//!
//! Three invariants are enforced rather than documented.
//!
//! **`Certain` survives only when nothing was derived.** The provider already
//! computes this with [`artm_provider::confidence_for`], and this module
//! recomputes it from the `Derivation` list rather than trusting the field. Two
//! independent calculations of the same honesty rule is cheap; a provider bug
//! that promotes a guess to a fact in the roster is not.
//!
//! **Every `tool_use` id gets a `tool_result`, or the turn cannot be
//! completed.** A `tool_use` block with no matching result in the next user
//! message is a 400 on the *next* request, which is a failure that shows up one
//! turn away from its cause. [`Run::finish_turn`] refuses instead, naming the
//! ids, and it batches every result into a **single** user message because two
//! adjacent user messages are also a 400 — `Conversation::validate` checks for
//! exactly that, and the run loop assembling tool results is the kind of code
//! where an early `continue` leaves two of them side by side.
//!
//! **`Finished` is resumable and `Failed` is not.** [`TaskState::is_terminal`]
//! excludes `Finished` on purpose: answering a finished run puts it back to
//! work, which is why `finish` is a decision and not an exit.
//!
//! ## Why the transcript is held here rather than written by the loop
//!
//! [ADR-0040] makes the conversation survive the process holding it, and the
//! file is [`crate::transcript`]'s. What this module owns is the *coupling*: a
//! `Run` holds an optional [`RunTranscript`] and every push to the conversation
//! appends to it, in the same statement. The loop cannot forget to write a
//! turn, because the loop is not what writes it — there is no code path that
//! grows the conversation and leaves the file behind, which is the failure the
//! alternative design has on every new call site.
//!
//! A failing append does **not** fail the run. The conversation in memory is
//! intact, the turn was paid for and its thinking blocks are signed; throwing
//! that away because a disk filled would turn a lost *capability* into a lost
//! *run*. What a fault must not be is silent, so the transcript is dropped on
//! the first error — one error, not one per turn — and the sentence is kept for
//! [`Run::transcript_fault`], which is how a caller tells a person that this
//! run stopped being recoverable and when.
//!
//! [ADR-0040]: ../../../SPEC.md

use std::time::{Duration, Instant};

use artm_core::{Confidence, OutcomeClass, RunId, TaskState};
use artm_provider::{Conversation, Decision, Ledger, Message, TurnDecision};
use artm_shell::{TurnIntent, TurnOutcome};

use crate::limits::{LimitStop, Spent};
use crate::settings::RunSettings;
use crate::transcript::RunTranscript;

/// One answer to one `tool_use` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub text: String,
    /// The documented way to tell the model its tool call failed, which lets it
    /// recover instead of repeating itself.
    pub is_error: bool,
}

impl ToolResult {
    #[must_use]
    pub fn ok(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self { tool_use_id: id.into(), text: text.into(), is_error: false }
    }

    #[must_use]
    pub fn error(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self { tool_use_id: id.into(), text: text.into(), is_error: true }
    }
}

/// One agent run.
///
/// Owns the conversation and the state, and nothing else: no provider, no
/// shell, no sandbox. That separation is what lets the whole state machine be
/// tested without a pty and without a network, and it is the same split
/// `artm-shell` draws between its core and its driver.
#[derive(Debug)]
pub struct Run {
    id: RunId,
    settings: RunSettings,
    conversation: Conversation,

    state: TaskState,
    confidence: Confidence,
    /// Every state this run has asserted, in order, including repeats.
    ///
    /// Repeats are kept because two consecutive `Working` turns are two facts
    /// rather than one: the roster shows a state, but the transcript shows a
    /// run, and a timeline that collapsed them would hide a turn.
    timeline: Vec<TaskState>,

    started: Instant,
    /// When the current turn's model call or command began. `None` between
    /// turns and while suspended.
    turn_started: Option<Instant>,
    turns: u32,

    description: String,
    question: Option<String>,
    /// The answers [`Self::question`] offered, in the model's order. Empty
    /// whenever there is no question, and for a question that offered none.
    options: Vec<String>,
    summary: Option<String>,
    outcome: Option<OutcomeClass>,
    stop_reason: Option<String>,
    /// The ceiling that stopped this run, while that is what stopped it.
    /// What [`Self::grant_turns`] checks: only a run the turn ceiling ended
    /// can be given more turns and carry on as it was.
    limit: Option<LimitStop>,

    /// `tool_use` ids from the last assistant turn that still need answering.
    pending: Vec<String>,

    /// Where the conversation is written as it grows, if anywhere.
    ///
    /// `None` for a run nobody asked to persist — every test in this crate, and
    /// any caller with no run directory — and `None` again after a write
    /// failed, which is what `transcript_fault` then says.
    transcript: Option<RunTranscript>,
    /// Why this run stopped being recoverable, if it did.
    transcript_fault: Option<String>,

    /// What this run has spent across every provider and every process that
    /// has driven it. `elapsed` here is the wall time of *earlier* processes;
    /// this one's is added from `started` when the total is read.
    spend: Spent,
    /// The run directory [`Spent`] is written to after every call, if this
    /// run is being written down at all.
    spend_dir: Option<std::path::PathBuf>,
}

impl Run {
    /// A run that has been launched and not yet taken a turn.
    #[must_use]
    pub fn new(id: RunId, settings: RunSettings, conversation: Conversation, now: Instant) -> Self {
        Self {
            id,
            settings,
            conversation,
            state: TaskState::Starting,
            // Starting is observed: artm launched it. Nothing was derived.
            confidence: Confidence::Certain,
            timeline: vec![TaskState::Starting],
            started: now,
            turn_started: None,
            turns: 0,
            description: String::new(),
            question: None,
            options: Vec::new(),
            summary: None,
            outcome: None,
            stop_reason: None,
            limit: None,
            pending: Vec::new(),
            transcript: None,
            transcript_fault: None,
            spend: Spent::default(),
            spend_dir: None,
        }
    }

    /// A run recovered from a transcript.
    ///
    /// **It does not come back as `Working`**, which is
    /// [ADR-0040](../../../SPEC.md)'s honesty rule and the whole difficulty of
    /// the recovering half: nothing is working on it yet.
    ///
    /// Which state it *does* come back as is read off the conversation's
    /// shape, because the shape is what says where the process died:
    ///
    /// - **It owes an answer** — the transcript ends on an assistant turn
    ///   whose `tool_use` nothing answered, so the process died *mid-turn*.
    ///   The run is `AwaitingInput`, and the person's next message becomes the
    ///   tool results. This is what keeps a question asked a moment before the
    ///   crash from being discarded.
    /// - **It is ready to send** — the transcript ends on a user message, so
    ///   the process died *between* turns with everything the model needs. The
    ///   run is `Starting`: artm started it and no turn has happened yet, which
    ///   is exactly what was observed and is not a claim that one is in flight.
    ///
    /// The discontinuity — a new shell, an environment the old one's commands
    /// are not in — is **not** a message. It cannot be: a restored
    /// conversation ends on a user message and roles must alternate, so there
    /// is nowhere to put one. It goes in the system prompt's volatile half,
    /// which the caller rebuilds before restoring; see [`crate::resume()`].
    #[must_use]
    pub fn resumed(
        id: RunId,
        settings: RunSettings,
        conversation: Conversation,
        pending: Vec<String>,
        now: Instant,
    ) -> Self {
        let owes_an_answer = !pending.is_empty();
        // A turn that was recorded and never answered *without* a tool call
        // in it -- a refusal that kept its text, a turn cut off at max_tokens.
        // Not sendable as it stands, and nothing is owed to it, so the run
        // waits for the person: their next message is what follows it.
        // Rewinding it off instead would discard a turn that was paid for.
        let ends_on_the_model = conversation
            .messages()
            .last()
            .is_some_and(|m| m.role == artm_provider::Role::Assistant);
        let mut run = Self::new(id, settings, conversation, now);
        run.pending = pending;
        run.description = "recovered from its transcript".to_owned();
        if owes_an_answer {
            run.enter(TaskState::AwaitingInput);
        } else if ends_on_the_model {
            run.question = Some(
                "The model's last turn ended without a decision before artm stopped. \
                 Reply to carry on."
                    .to_owned(),
            );
            run.enter(TaskState::AwaitingInput);
        }
        run
    }

    /// Carry on from what this run had already spent, as read back by
    /// [`Spent::read`]. The ceilings count it, so a resumed run does not get
    /// a fresh budget.
    pub fn seed_spend(&mut self, spent: Spent) {
        self.spend = spent;
    }

    /// Write this run's conversation to `transcript` from here on.
    ///
    /// `transcript` must already hold every message this run holds: that is
    /// what [`RunTranscript::begin`] leaves behind for a fresh run and what
    /// [`RunTranscript::resume`] opens for a recovered one. Nothing is written
    /// now — the pairing is the constructor's job, and doing it again here
    /// would duplicate the conversation a recovered run was restored from.
    ///
    /// The run's spend is written to the same directory from then on — see
    /// [`crate::limits`] — so a run that can be resumed resumes its budget too.
    pub fn attach_transcript(&mut self, transcript: RunTranscript) {
        tracing::debug!(run = %self.id, path = %transcript.path().display(), "transcript attached");
        self.spend_dir = transcript.path().parent().map(std::path::Path::to_path_buf);
        self.transcript = Some(transcript);
        self.transcript_fault = None;
    }

    /// Why this run is no longer being written down, if it is not.
    ///
    /// `Some` only after a transcript that was attached failed a write. A run
    /// that never had one is `None`, because nothing was lost: nobody asked.
    #[must_use]
    pub fn transcript_fault(&self) -> Option<&str> {
        self.transcript_fault.as_deref()
    }

    /// Where the last `/clear` or `/retry` put the transcript it replaced, if
    /// this run is being written down and one has happened.
    #[must_use]
    pub fn put_aside_transcript(&self) -> Option<&std::path::Path> {
        self.transcript.as_ref().and_then(RunTranscript::put_aside)
    }

    /// Append the message just pushed, if this run is being written down.
    ///
    /// Called from every site that grows the conversation, immediately after
    /// the push, so the two cannot drift. See the module doc for why a failure
    /// here does not fail the run.
    fn persist_last(&mut self) {
        let Some(transcript) = self.transcript.as_mut() else { return };
        let Some(message) = self.conversation.messages().last() else { return };
        let fault = match transcript.append(message) {
            Ok(()) => return,
            Err(e) => format!("{}: {e}", transcript.path().display()),
        };
        tracing::error!(
            run = %self.id,
            %fault,
            "the transcript could not be appended to; this run is no longer recoverable"
        );
        self.transcript = None;
        self.transcript_fault = Some(fault);
    }

    #[must_use]
    pub const fn id(&self) -> RunId {
        self.id
    }

    #[must_use]
    pub const fn settings(&self) -> &RunSettings {
        &self.settings
    }

    #[must_use]
    pub const fn state(&self) -> TaskState {
        self.state
    }

    #[must_use]
    pub const fn confidence(&self) -> Confidence {
        self.confidence
    }

    #[must_use]
    pub fn timeline(&self) -> &[TaskState] {
        &self.timeline
    }

    #[must_use]
    pub const fn turns(&self) -> u32 {
        self.turns
    }

    /// One line for the roster — what you read when you glance left to see what
    /// six agents are doing.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The question the model asked, when the run is `AwaitingInput` because it
    /// called `ask_user`.
    ///
    /// `None` for an `AwaitingInput` that came from a blocked command rather
    /// than from a question, which is a distinction the user needs: one has an
    /// answer to type into artm, the other has an answer to type into the
    /// shell.
    #[must_use]
    pub fn question(&self) -> Option<&str> {
        self.question.as_deref()
    }

    /// The answers the open question offered to choose from; empty when it
    /// offered none, or when there is no question.
    #[must_use]
    pub fn options(&self) -> &[String] {
        &self.options
    }

    /// What the model said it did, once it called `finish`.
    #[must_use]
    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    #[must_use]
    pub const fn outcome(&self) -> Option<OutcomeClass> {
        self.outcome
    }

    /// Why the run stopped, when artm stopped it rather than the model.
    #[must_use]
    pub fn stop_reason(&self) -> Option<&str> {
        self.stop_reason.as_deref()
    }

    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// `tool_use` ids still waiting for a result.
    #[must_use]
    pub fn pending_tool_results(&self) -> &[String] {
        &self.pending
    }

    #[must_use]
    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    /// How long the current turn has been going, if one is.
    #[must_use]
    pub fn turn_elapsed(&self, now: Instant) -> Option<Duration> {
        self.turn_started.map(|t| now.saturating_duration_since(t))
    }

    /// What this run has used: every call it made through every provider,
    /// and its wall time across every process that has driven it.
    #[must_use]
    pub fn spent(&self, now: Instant) -> Spent {
        Spent { elapsed: self.spend.elapsed.saturating_add(self.elapsed(now)), ..self.spend }
    }

    /// Add what one provider call cost, read as the change in that provider's
    /// ledger, and write the new total down.
    ///
    /// Called around every call, successful or not, so a provider rebuilt
    /// between turns — `/key`, a vendor switch — cannot reset the count. A
    /// write that fails is logged and does not fail the run: the ceiling still
    /// holds in this process, and only a resume after it would undercount.
    pub fn absorb_call(&mut self, before: &Ledger, after: &Ledger, now: Instant) {
        self.spend.absorb(before, after);
        let Some(dir) = self.spend_dir.as_deref() else { return };
        if let Err(e) = self.spent(now).write(dir) {
            tracing::warn!(run = %self.id, error = %e, "the run's spend could not be written down");
        }
    }

    /// Whether the run is waiting on the human rather than on artm.
    #[must_use]
    pub const fn is_suspended(&self) -> bool {
        matches!(self.state, TaskState::AwaitingInput | TaskState::Finished)
    }

    /// Replace this run's conversation, keeping its identity and its budget.
    ///
    /// The one way a run's conversation changes without the run ending, and
    /// therefore the thing `/clear` and `/retry` are both built out of.
    /// `/clear` hands it a fresh conversation carrying a new objective;
    /// `/retry` hands it the same conversation truncated to just before the
    /// last turn.
    ///
    /// **A prefix is safe where an edit is not**, which is why `/retry` is
    /// expressible at all. `Conversation` is append-only by construction and
    /// deliberately has no `truncate`: editing an earlier turn invalidates
    /// every signed thinking block after it. Dropping a *suffix* leaves every
    /// surviving message untouched, so the signatures that remain are still
    /// bound to the conversation they were issued for.
    ///
    /// **The turn count is not reset, and that is deliberate.** `turns` is what
    /// the per-run ceilings are checked against, so resetting it would make
    /// `/clear` a way to spend past a limit the user set. It counts model calls
    /// this run has made, which is what a budget should bound; a new
    /// conversation is not a new budget.
    ///
    /// The transcript is rotated rather than appended to, so that the file on
    /// disk agrees with the conversation in memory: see
    /// [`RunTranscript::restart`]. A run that was not being written down stays
    /// that way — nobody asked for a transcript, so none is started here.
    pub fn restart(
        &mut self,
        conversation: Conversation,
        model: artm_provider::Model,
        now: Instant,
    ) -> artm_core::Result<()> {
        conversation.validate().map_err(artm_core::Error::Protocol)?;
        if let Some(existing) = self.transcript.as_ref() {
            let dir = existing
                .path()
                .parent()
                .ok_or_else(|| {
                    artm_core::Error::Config(format!(
                        "the transcript at {} has no directory to rotate within",
                        existing.path().display()
                    ))
                })?
                .to_path_buf();
            // Dropped before the rename, so the old file is closed when it
            // moves and the new one is the only thing this run holds open.
            self.transcript = None;
            self.transcript = Some(RunTranscript::restart(&dir, model, &conversation)?);
        }
        self.conversation = conversation;
        self.question = None;
        self.options.clear();
        self.summary = None;
        self.outcome = None;
        self.stop_reason = None;
        self.limit = None;
        self.pending.clear();
        self.turn_started = Some(now);
        self.enter(TaskState::Working);
        tracing::info!(run = %self.id, turns = self.turns, "the conversation was replaced");
        Ok(())
    }

    /// How many messages this run's conversation holds.
    ///
    /// The number `/retry` records before a turn and rewinds to afterwards.
    /// Exposed as a count rather than as the messages themselves because a
    /// caller that held the messages would be holding a second copy of the
    /// conversation, which is the thing this type exists to be the only one of.
    #[must_use]
    pub fn conversation_len(&self) -> usize {
        self.conversation.len()
    }

    /// This run's conversation truncated to its first `len` messages.
    ///
    /// `None` when `len` is not a prefix this run has, or when the prefix
    /// would not be a conversation the API accepts — it has to end on a user
    /// message, which the point just before a turn always does.
    #[must_use]
    pub fn conversation_prefix(&self, len: usize) -> Option<Conversation> {
        if len == 0 || len > self.conversation.len() {
            return None;
        }
        let messages = self.conversation.messages().get(..len)?.to_vec();
        Conversation::restore(self.conversation.system().clone(), messages).ok()
    }

    // --------------------------------------------------------------- turns

    /// Check the ceilings and open a turn, or say which ceiling stopped the run.
    ///
    /// The check is here, before the model call, because checking afterwards
    /// means paying for the turn that crosses the line. A refusal puts the run
    /// in `Failed` with a reason naming the key to raise — see ADR-0028.
    pub fn begin_turn(&mut self, now: Instant) -> std::result::Result<(), LimitStop> {
        if let Some(stop) = self.settings.limits.check(&self.spent(now)) {
            self.stop_at_limit(stop);
            return Err(stop);
        }
        self.turn_started = Some(now);
        Ok(())
    }

    /// Record a model turn: append its reply verbatim and adopt its decision.
    ///
    /// The reply goes in unchanged. Thinking blocks on this model generation are
    /// signed and bound to the conversation that produced them, so an edit to
    /// history is a 400 rather than a cache miss, and the way not to edit it is
    /// to append what arrived.
    ///
    /// **An empty reply is not recorded.** A call the provider gave up on with
    /// nothing billed to keep has no content, and an assistant message with
    /// none is a 400 on the next request; the decision is still adopted.
    pub fn record_decision(&mut self, decision: &TurnDecision, now: Instant) {
        if !decision.reply.is_empty() {
            self.conversation.push_assistant(decision.reply.clone());
            self.persist_last();
        }
        self.pending = decision.tool_use_ids.clone();
        self.turns = self.turns.saturating_add(1);
        self.turn_started = Some(now);
        self.description = decision.description.clone();
        self.question = None;
        self.options.clear();
        self.summary = None;

        // Recomputed rather than copied. `Certain` is a claim about the whole
        // product's central promise, and it costs nothing to check it twice.
        self.confidence = if decision.derivations.is_empty() {
            decision.confidence
        } else {
            decision.confidence.min(Confidence::Medium)
        };

        match &decision.decision {
            Decision::Act(TurnIntent::Command { .. }) => {}
            Decision::Act(TurnIntent::Question { text, options }) => {
                self.question = Some(text.clone());
                self.options.clone_from(options);
            }
            Decision::Act(TurnIntent::Done { summary }) => {
                self.summary = Some(summary.clone());
                self.outcome = Some(OutcomeClass::Success);
            }
            Decision::Refused(refusal) => {
                self.outcome = Some(OutcomeClass::Failure);
                self.stop_reason = Some(refusal.reason.clone());
            }
        }

        self.enter(decision.task_state());
    }

    /// What the shell did with a dispatched command.
    ///
    /// This does **not** set the state: the model's decision already did, and a
    /// non-zero exit is ordinary information to an agent rather than a run-level
    /// failure. What an outcome can do is lower the confidence, and one of them
    /// does: a turn whose framing channels disagreed is exactly
    /// [`Confidence::Low`]'s definition — contradicting evidence — so the run
    /// says so rather than reporting the command's exit as a fact.
    pub fn record_outcome(&mut self, outcome: &TurnOutcome) {
        match outcome {
            TurnOutcome::FramingLost { reason, .. } => {
                tracing::warn!(run = %self.id, %reason, "framing lost; the turn is not a fact");
                self.confidence = Confidence::Low;
            }
            TurnOutcome::Interrupted { note, .. } => {
                tracing::info!(run = %self.id, %note, "the turn was interrupted");
            }
            TurnOutcome::ShellUnavailable { holder } => {
                tracing::info!(run = %self.id, %holder, "nothing was dispatched");
            }
            TurnOutcome::Declined { reason } => {
                tracing::info!(run = %self.id, %reason, "the person declined the command");
            }
            TurnOutcome::Finished { .. } | TurnOutcome::Detached { .. } => {}
        }
        if let Some(text) = outcome.text()
            && text.confidence < self.confidence
        {
            self.confidence = text.confidence;
        }
    }

    /// Answer every outstanding `tool_use` id and close the turn.
    ///
    /// One user message, whatever the number of results, because two adjacent
    /// user messages are a 400. `note` is appended as a trailing text block —
    /// the live-jobs preamble, or what a human did to the shell while the model
    /// was not driving.
    ///
    /// Refuses, rather than sending, when an id is unanswered or unknown: both
    /// are a 400 on the next request, one turn away from the mistake.
    pub fn finish_turn(
        &mut self,
        results: &[ToolResult],
        note: Option<&str>,
    ) -> artm_core::Result<()> {
        for r in results {
            if !self.pending.contains(&r.tool_use_id) {
                return Err(artm_core::Error::Protocol(format!(
                    "tool_result for {:?}, which the last assistant turn did not ask for; \
                     an unmatched tool_result is a 400",
                    r.tool_use_id
                )));
            }
        }
        let unanswered: Vec<&str> = self
            .pending
            .iter()
            .map(String::as_str)
            .filter(|id| !results.iter().any(|r| r.tool_use_id == *id))
            .collect();
        if !unanswered.is_empty() {
            return Err(artm_core::Error::Protocol(format!(
                "no tool_result for {}: every tool_use block in the replayed assistant turn \
                 needs one or the next request is a 400",
                unanswered.join(", ")
            )));
        }

        let mut content = Vec::with_capacity(results.len() + 1);
        for r in results {
            // Built through the provider's own constructor so the block shape,
            // including `is_error`, has exactly one definition.
            content.extend(Message::tool_result(&r.tool_use_id, &r.text, r.is_error).content);
        }
        // With no results to send, a note alone answers nothing -- and when no
        // assistant turn was recorded (a refusal with nothing to keep) it would
        // be a second user message in a row. Either way an empty message is a
        // 400. The note is not lost: every turn carries the current one.
        let after_the_model = self
            .conversation
            .messages()
            .last()
            .is_some_and(|m| m.role == artm_provider::Role::Assistant);
        if !(results.is_empty() && !after_the_model)
            && let Some(note) = note.filter(|n| !n.trim().is_empty())
        {
            content.extend(Message::user_text(note).content);
        }
        self.pending.clear();
        self.turn_started = None;
        if content.is_empty() {
            return Ok(());
        }
        self.conversation.push(Message { role: artm_provider::Role::User, content });
        self.persist_last();
        self.conversation.validate().map_err(artm_core::Error::Protocol)
    }

    // ------------------------------------------------------------- the human

    /// The human answers. A suspended run goes back to work.
    ///
    /// The answer *is* the `tool_result` for the `ask_user` or `finish` call
    /// that suspended the run, which is why this is one method and not two: a
    /// separate "push a user message" path would leave the tool call
    /// unanswered and 400 on the next turn.
    ///
    /// Refused for a run that is neither `AwaitingInput` nor `Finished`, and for
    /// a terminal one. `Failed` and `Killed` are over; `Finished` is not.
    pub fn answer(&mut self, text: impl Into<String>, now: Instant) -> artm_core::Result<()> {
        if !self.is_suspended() {
            return Err(artm_core::Error::Refused(format!(
                "this run is {}, not waiting on you; there is nothing to answer",
                self.state
            )));
        }
        let text = text.into();
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            self.conversation.push(Message::user_text(text));
        } else {
            let mut content = Vec::with_capacity(pending.len());
            for (i, id) in pending.iter().enumerate() {
                let body = if i == 0 {
                    text.clone()
                } else {
                    // A turn refused for carrying two calls still has two ids to
                    // answer, and the second one gets the truth about why.
                    "Not acted on: this turn carried more than one decision.".to_owned()
                };
                content.extend(Message::tool_result(id, body, i != 0).content);
            }
            self.conversation.push(Message { role: artm_provider::Role::User, content });
        }
        self.persist_last();
        self.question = None;
        self.options.clear();
        self.summary = None;
        self.outcome = None;
        self.stop_reason = None;
        self.turn_started = Some(now);
        self.enter(TaskState::Working);
        self.conversation.validate().map_err(artm_core::Error::Protocol)
    }

    // ----------------------------------------------------------- artm's own

    /// A turn that has outlived `run.stalled_after`.
    ///
    /// Returns whether the state changed, so a caller does not publish an event
    /// per tick. `Stalled` is not terminal: the turn may still end, and if it
    /// does the next decision replaces this.
    pub fn check_stall(&mut self, now: Instant) -> bool {
        let Some(after) = self.settings.turn.stalled_after else { return false };
        let Some(elapsed) = self.turn_elapsed(now) else { return false };
        if elapsed < after || self.state == TaskState::Stalled {
            return false;
        }
        self.stop_reason = Some(format!(
            "no turn boundary for {}s, past run.stalled_after = {}s",
            elapsed.as_secs(),
            after.as_secs()
        ));
        // Observed, not derived: artm dispatched the turn and holds the clock.
        self.confidence = Confidence::Certain;
        self.enter(TaskState::Stalled);
        true
    }

    /// Stop the run because a ceiling was reached.
    pub fn stop_at_limit(&mut self, stop: LimitStop) {
        tracing::info!(run = %self.id, key = stop.key(), "run stopped by a limit");
        self.stop_reason = Some(stop.to_string());
        self.outcome = Some(match stop {
            LimitStop::Wall { .. } => OutcomeClass::Timeout,
            LimitStop::Turns { .. } | LimitStop::Tokens { .. } => OutcomeClass::Failure,
        });
        self.confidence = Confidence::Certain;
        self.description = format!("stopped: {}", stop.key());
        self.enter(TaskState::Failed);
        self.limit = Some(stop);
    }

    /// Give a run the turn ceiling stopped `more` turns past those it has
    /// taken, and take it up again where it stopped. Returns the new ceiling.
    ///
    /// **For this run only.** The configuration is not written: a person who
    /// decides, looking at one run, that it deserves twenty more turns has not
    /// decided that every run should get them. A resumed run reads its ceiling
    /// from the configuration again, and that is deliberate for the same
    /// reason.
    ///
    /// **Nothing is replayed or rewound.** The ceiling is checked before the
    /// model call, so a run it stopped has its conversation exactly as the
    /// next call would have sent it, and the run goes back to `Working` with
    /// the spend it had: the other two ceilings still count from where they
    /// were.
    ///
    /// # Errors
    ///
    /// When anything other than the turn ceiling ended the run, or it has not
    /// ended: a run the wall or token ceiling stopped would stop again on its
    /// first call, and one stopped by a person or by a fault is not out of
    /// turns. The message says which.
    pub fn grant_turns(&mut self, more: u32, now: Instant) -> std::result::Result<u32, String> {
        match (self.state, self.limit) {
            (TaskState::Failed, Some(LimitStop::Turns { .. })) => {}
            (TaskState::Failed, Some(other)) => {
                return Err(format!(
                    "this run was stopped by {}, not by its turn ceiling, so more turns would \
                     not carry it on",
                    other.key()
                ));
            }
            (state, _) if state.is_terminal() => {
                return Err(
                    "this run did not stop at its turn ceiling, so it is not out of turns".into()
                );
            }
            _ => return Err("this run has not stopped, so it has turns left".into()),
        }
        if more == 0 {
            return Err("zero more turns would stop it again at once".into());
        }
        let ceiling = self.spent(now).turns.saturating_add(more);
        self.settings.limits.max_turns = Some(ceiling);
        tracing::info!(run = %self.id, more, ceiling, "more turns granted");
        self.limit = None;
        self.stop_reason = None;
        self.outcome = None;
        self.description = format!("carrying on: run.max_turns = {ceiling} for this run");
        self.confidence = Confidence::Certain;
        self.enter(TaskState::Working);
        Ok(ceiling)
    }

    /// Stop the run because artm itself is wrong — an `Err` from the provider,
    /// a shell that cannot be relaunched, a sandbox that cannot be built.
    pub fn fail(&mut self, reason: impl std::fmt::Display) {
        let reason = reason.to_string();
        tracing::error!(run = %self.id, %reason, "run failed");
        self.stop_reason = Some(reason);
        self.limit = None;
        self.outcome = Some(OutcomeClass::Failure);
        self.enter(TaskState::Failed);
    }

    /// The user, or artm's teardown, killed it.
    pub fn kill(&mut self, reason: impl std::fmt::Display) {
        let reason = reason.to_string();
        tracing::info!(run = %self.id, %reason, "run killed");
        self.stop_reason = Some(reason);
        self.limit = None;
        self.outcome = Some(OutcomeClass::UserAbort);
        self.confidence = Confidence::Certain;
        self.enter(TaskState::Killed);
    }

    /// The run's shell is unusable and artm cannot say what the run is doing.
    ///
    /// `Unknown` survives for exactly this: a shell whose framing broke, where
    /// artm would rather say "I cannot tell" than assert something false about
    /// a run you are relying on.
    pub fn lose_the_thread(&mut self, reason: impl std::fmt::Display) {
        let reason = reason.to_string();
        tracing::warn!(run = %self.id, %reason, "cannot determine this run's state");
        self.stop_reason = Some(reason);
        self.confidence = Confidence::Low;
        self.enter(TaskState::Unknown);
    }

    fn enter(&mut self, state: TaskState) {
        if self.state != state {
            tracing::debug!(run = %self.id, from = %self.state, to = %state, "run state");
        }
        self.state = state;
        self.timeline.push(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_provider::{
        Derivation, OutputBrief, Refusal, RefusalKind, StopReason, SystemPrompt, ToolSet,
        TurnSpend, Usage,
    };
    use artm_shell::{Budget, TurnText};
    use serde_json::json;

    use crate::transcript::{self, tests::Scratch};

    fn run() -> Run {
        run_with(RunSettings::default())
    }

    fn run_with(settings: RunSettings) -> Run {
        let brief: OutputBrief = Budget::default().into();
        let convo =
            Conversation::new(SystemPrompt::harness(ToolSet::full(), brief), "fix the build");
        Run::new(<RunId as artm_core::Key>::from_parts(0, 1), settings, convo, Instant::now())
    }

    /// ADR-0040's honesty rule, which is the whole difficulty of recovery: a
    /// re-spawned agent must **not** come back as `Working`, because nothing
    /// is working on it yet.
    #[test]
    fn a_resumed_run_never_comes_back_working() {
        let conversation = Conversation::new(
            SystemPrompt::harness(ToolSet::full(), Budget::default().into()),
            "fix the build",
        );
        // Ready to send: it died between turns.
        let ready = Run::resumed(
            <RunId as artm_core::Key>::from_parts(0, 1),
            RunSettings::default(),
            conversation.clone(),
            Vec::new(),
            Instant::now(),
        );
        assert_eq!(ready.state(), TaskState::Starting, "artm started it; no turn has happened");
        assert_ne!(ready.state(), TaskState::Working);
        assert_eq!(ready.turns(), 0);

        // Owes an answer: it died mid-turn.
        let owing = Run::resumed(
            <RunId as artm_core::Key>::from_parts(0, 1),
            RunSettings::default(),
            conversation,
            vec!["toolu_1".to_owned()],
            Instant::now(),
        );
        assert_eq!(owing.state(), TaskState::AwaitingInput, "the loop blocks on the person");
        assert!(owing.is_suspended());
        assert_ne!(owing.state(), TaskState::Working);
    }

    /// A question asked just before the crash is answered properly rather than
    /// arriving as a reply to nothing: the unanswered `tool_use` ids come back
    /// with the run and `answer` supplies their results.
    #[test]
    fn a_resumed_run_answers_the_call_that_was_outstanding() {
        let mut conversation = Conversation::new(
            SystemPrompt::harness(ToolSet::full(), Budget::default().into()),
            "fix the build",
        );
        conversation.push_assistant(vec![json!({
            "type": "tool_use", "id": "toolu_9", "name": "ask_user",
            "input": {"question": "May I force-push?"}
        })]);
        let mut r = Run::resumed(
            <RunId as artm_core::Key>::from_parts(0, 1),
            RunSettings::default(),
            conversation,
            vec!["toolu_9".to_owned()],
            Instant::now(),
        );
        assert_eq!(r.pending_tool_results(), ["toolu_9"]);
        r.answer("yes", Instant::now()).expect("answered");

        let last = r.conversation().messages().last().expect("a message");
        assert_eq!(last.content[0]["type"], "tool_result");
        assert_eq!(last.content[0]["tool_use_id"], "toolu_9");
        // And the conversation is sendable again, which it was not on disk.
        assert!(r.conversation().validate().is_ok());
    }

    /// `/clear`: a new conversation, the same run. The budget is the part
    /// people would get wrong — resetting it would make `/clear` a way to
    /// spend past a limit the user set.
    #[test]
    fn restarting_replaces_the_conversation_and_keeps_the_budget() {
        let mut r = run();
        r.record_decision(
            &decision(
                Decision::Act(TurnIntent::Done { summary: "done".into() }),
                Vec::new(),
                &["t1"],
            ),
            Instant::now(),
        );
        let turns_before = r.turns();
        let id_before = r.id();

        let fresh = Conversation::new(r.conversation().system().clone(), "something else");
        r.restart(fresh, artm_provider::Model::default(), Instant::now()).expect("restarted");

        assert_eq!(r.conversation().len(), 1, "one message: the new objective");
        assert_eq!(r.turns(), turns_before, "the budget is not refilled by clearing");
        assert_eq!(r.id(), id_before, "and it is the same run");
        assert_eq!(r.state(), TaskState::Working);
        assert_eq!(r.question(), None);
        assert_eq!(r.summary(), None);
        assert!(r.pending_tool_results().is_empty(), "nothing is owed to the old turn");
    }

    /// `/retry`: a prefix is safe where an edit is not. Dropping a suffix
    /// leaves every surviving message untouched, so the signed blocks that
    /// remain are still bound to the conversation they were issued for.
    #[test]
    fn a_conversation_can_be_rewound_to_a_prefix_but_not_past_its_end() {
        let mut r = run();
        let before = r.conversation_len();
        assert_eq!(before, 1);
        r.record_decision(
            &decision(
                Decision::Act(TurnIntent::Question {
                    text: "which one?".into(),
                    options: Vec::new(),
                }),
                Vec::new(),
                &["t1"],
            ),
            Instant::now(),
        );
        assert!(r.conversation_len() > before, "the turn was appended");

        let rewound = r.conversation_prefix(before).expect("a prefix is a conversation");
        assert_eq!(rewound.len(), before);

        assert_eq!(r.conversation_prefix(0), None, "an empty conversation is not one");
        assert_eq!(r.conversation_prefix(r.conversation_len() + 1), None, "past the end");

        r.restart(rewound, artm_provider::Model::default(), Instant::now()).expect("rewound");
        assert_eq!(r.conversation_len(), before, "back to just before the turn");
        assert_eq!(r.state(), TaskState::Working, "and ready to ask again");
    }

    /// A run that was being written down still is afterwards, and the old file
    /// is kept: see `RunTranscript::restart`.
    #[test]
    fn restarting_rotates_the_transcript_rather_than_appending_to_it() {
        let s = Scratch::new("state-restart");
        let mut r = run();
        let t = transcript::RunTranscript::begin(
            &s.0,
            artm_provider::Model::default(),
            r.conversation(),
        )
        .expect("a transcript");
        r.attach_transcript(t);

        let fresh = Conversation::new(r.conversation().system().clone(), "something else");
        r.restart(fresh, artm_provider::Model::default(), Instant::now()).expect("restarted");

        assert!(s.0.join("conversation.1.jsonl").exists(), "the old one is kept");
        assert_eq!(r.transcript_fault(), None, "and the run is still being written down");
        let restored = transcript::read(&s.0).expect("readable").expect("present");
        assert_eq!(restored.conversation.len(), 1, "the new file holds the new conversation");
    }

    /// A run nobody asked to persist stays that way: a restart does not quietly
    /// start writing one.
    #[test]
    fn restarting_a_run_with_no_transcript_starts_none() {
        let mut r = run();
        let fresh = Conversation::new(r.conversation().system().clone(), "x");
        r.restart(fresh, artm_provider::Model::default(), Instant::now()).expect("restarted");
        assert_eq!(r.transcript_fault(), None);
    }

    fn decision(d: Decision, derivations: Vec<Derivation>, ids: &[&str]) -> TurnDecision {
        TurnDecision {
            confidence: artm_provider::confidence_for(&derivations),
            decision: d,
            derivations,
            stop: StopReason::ToolUse,
            description: "a turn".into(),
            narration: None,
            reply: ids
                .iter()
                .map(|id| json!({ "type": "tool_use", "id": id, "name": "bash", "input": {} }))
                .collect(),
            tool_use_ids: ids.iter().map(|s| (*s).to_owned()).collect(),
            spend: TurnSpend::new(artm_provider::Model::Opus55, Usage::default()),
            latency: Duration::ZERO,
            request_id: None,
        }
    }

    fn command(ids: &[&str]) -> TurnDecision {
        decision(
            Decision::Act(TurnIntent::Command { command: "cargo test".into(), async_after: None }),
            Vec::new(),
            ids,
        )
    }

    fn question(ids: &[&str]) -> TurnDecision {
        decision(
            Decision::Act(TurnIntent::Question {
                text: "rebase or merge?".into(),
                options: Vec::new(),
            }),
            Vec::new(),
            ids,
        )
    }

    fn done(ids: &[&str]) -> TurnDecision {
        decision(Decision::Act(TurnIntent::Done { summary: "green".into() }), Vec::new(), ids)
    }

    // ---------------------------------------------------------- the transcript

    /// The coupling [ADR-0040] asks for, as one assertion: everything the
    /// conversation grew by is on disk, and nothing in the loop had to remember
    /// to put it there.
    ///
    /// Every push site is exercised — the model's reply, the batched tool
    /// results, and a person's answer — because the failure this prevents is a
    /// *new* push site that forgets the file, and the test that would catch
    /// that is one that covers all of them.
    ///
    /// [ADR-0040]: ../../../SPEC.md
    #[test]
    fn every_message_a_run_pushes_lands_in_its_transcript() {
        let s = Scratch::new("run-writes");
        let mut r = run();
        let t = RunTranscript::begin(s.path(), artm_provider::Model::Opus55, r.conversation())
            .expect("begin");
        r.attach_transcript(t);

        r.record_decision(&command(&["toolu_1"]), Instant::now());
        r.finish_turn(&[ToolResult::ok("toolu_1", "tests pass")], None).expect("closed");
        r.record_decision(&question(&["toolu_2"]), Instant::now());
        r.answer("merge", Instant::now()).expect("a question is answerable");

        let back = transcript::read(s.path()).expect("read").expect("a transcript exists");
        assert_eq!(
            back.conversation.messages(),
            r.conversation().messages(),
            "the file holds exactly the conversation, in order"
        );
        assert_eq!(back.conversation.system(), r.conversation().system());
        assert!(!back.dropped_partial_tail);
        assert!(r.transcript_fault().is_none(), "nothing went wrong, so nothing is reported");
    }

    /// The task message is written once: `begin` puts the conversation a run
    /// starts with on disk, and attaching does not write it again.
    #[test]
    fn the_task_the_run_started_with_is_written_exactly_once() {
        let s = Scratch::new("run-task-once");
        let mut r = run();
        let t = RunTranscript::begin(s.path(), artm_provider::Model::Opus55, r.conversation())
            .expect("begin");
        r.attach_transcript(t);

        let back = transcript::read(s.path()).expect("read").expect("exists");
        assert_eq!(back.conversation.len(), 1);
        assert_eq!(back.conversation.messages(), r.conversation().messages());
    }

    /// A run with no transcript is the ordinary case for every other test in
    /// this file, and it must stay silent: nothing was lost, because nobody
    /// asked for anything to be kept.
    #[test]
    fn a_run_nobody_asked_to_persist_reports_no_fault() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1"]), Instant::now());
        r.finish_turn(&[ToolResult::ok("toolu_1", "ok")], None).expect("closed");
        assert!(r.transcript_fault().is_none());
    }

    /// A disk that fills mid-run costs the run its recoverability and nothing
    /// else. The conversation carries on, the fault is reported once, and the
    /// transcript is dropped rather than retried every turn.
    #[test]
    fn a_failing_append_is_reported_once_and_does_not_fail_the_run() {
        let Some(broken) = RunTranscript::to_dev_full() else {
            // No /dev/full, so there is nothing here that can refuse a write.
            return;
        };
        let mut r = run();
        r.attach_transcript(broken);

        r.record_decision(&command(&["toolu_1"]), Instant::now());
        assert_eq!(r.state(), TaskState::Working, "the turn still happened");
        let fault = r.transcript_fault().expect("a lost transcript is never silent").to_owned();
        assert!(fault.contains("/dev/full"), "the fault names the file: {fault}");

        r.finish_turn(&[ToolResult::ok("toolu_1", "ok")], None)
            .expect("the run carries on without a transcript");
        assert_eq!(r.conversation().len(), 3, "the conversation in memory is intact");
        assert_eq!(
            r.transcript_fault(),
            Some(fault.as_str()),
            "one fault, from the first failure, not one per turn"
        );
    }

    /// The claim of the whole product, as one test.
    #[test]
    fn an_ask_user_call_is_awaiting_input_as_a_fact_not_a_guess() {
        let mut r = run();
        r.record_decision(&question(&["toolu_1"]), Instant::now());
        assert_eq!(r.state(), TaskState::AwaitingInput);
        assert_eq!(r.confidence(), Confidence::Certain);
        assert_eq!(r.question(), Some("rebase or merge?"));
        assert!(r.is_suspended());
    }

    #[test]
    fn a_derived_decision_is_never_reported_as_certain_even_if_the_provider_says_so() {
        let mut d = question(&["toolu_1"]);
        d.derivations = vec![Derivation::TextOnlyTurnReadAsQuestion];
        // A provider bug: a derivation recorded and the confidence left at
        // Certain. The roster must not repeat it.
        d.confidence = Confidence::Certain;
        let mut r = run();
        r.record_decision(&d, Instant::now());
        assert_eq!(r.confidence(), Confidence::Medium);
    }

    #[test]
    fn a_finished_run_is_not_terminal_and_can_be_answered_back_into_work() {
        let mut r = run();
        r.record_decision(&done(&["toolu_1"]), Instant::now());
        assert_eq!(r.state(), TaskState::Finished);
        assert!(!r.state().is_terminal());
        assert_eq!(r.outcome(), Some(OutcomeClass::Success));
        r.answer("also run clippy", Instant::now()).expect("a finished run is answerable");
        assert_eq!(r.state(), TaskState::Working);
        assert_eq!(r.outcome(), None, "resuming clears the outcome: it is not over after all");
    }

    #[test]
    fn a_failed_run_cannot_be_answered_because_it_is_over() {
        let mut r = run();
        r.fail("the credential could not be resolved");
        assert!(r.state().is_terminal());
        let e = r.answer("try again", Instant::now()).expect_err("a failed run is not answerable");
        assert!(matches!(e, artm_core::Error::Refused(_)), "{e:?}");
    }

    #[test]
    fn a_working_run_cannot_be_answered_because_nothing_asked_you_anything() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1"]), Instant::now());
        assert!(r.answer("hello", Instant::now()).is_err());
    }

    /// Every id, not just the one that produced the decision.
    #[test]
    fn every_tool_use_id_must_get_a_result_or_the_turn_cannot_be_closed() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1", "toolu_2"]), Instant::now());
        let e = r
            .finish_turn(&[ToolResult::ok("toolu_1", "ok")], None)
            .expect_err("an unanswered tool_use is a 400 on the next request");
        let text = e.to_string();
        assert!(text.contains("toolu_2"), "{text}");
        r.finish_turn(
            &[ToolResult::ok("toolu_1", "ok"), ToolResult::error("toolu_2", "not acted on")],
            None,
        )
        .expect("answering all of them closes the turn");
        assert!(r.pending_tool_results().is_empty());
    }

    #[test]
    fn a_tool_result_for_an_id_nobody_asked_about_is_refused() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1"]), Instant::now());
        let e = r
            .finish_turn(&[ToolResult::ok("toolu_1", "ok"), ToolResult::ok("toolu_9", "?")], None)
            .expect_err("an unmatched tool_result is also a 400");
        assert!(e.to_string().contains("toolu_9"), "{e}");
    }

    /// Two adjacent user messages are a 400 too, so every result from one turn
    /// has to share one message.
    #[test]
    fn all_of_a_turns_tool_results_go_in_one_user_message() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1", "toolu_2"]), Instant::now());
        r.finish_turn(
            &[ToolResult::ok("toolu_1", "a"), ToolResult::ok("toolu_2", "b")],
            Some("[job 1: running]"),
        )
        .expect("closed");
        let last = r.conversation().messages().last().expect("a message");
        assert_eq!(last.role, artm_provider::Role::User);
        assert_eq!(last.content.len(), 3, "two results and the note, in one message");
        r.conversation().validate().expect("roles alternate");
    }

    #[test]
    fn a_refusal_becomes_a_failed_run_carrying_the_models_own_reason() {
        let mut r = run();
        let d = decision(
            Decision::Refused(Refusal::permanent(
                RefusalKind::PolicyDecline { category: Some("cyber".into()) },
                "the model declined",
            )),
            Vec::new(),
            &["toolu_1"],
        );
        r.record_decision(&d, Instant::now());
        assert_eq!(r.state(), TaskState::Failed);
        assert_eq!(r.stop_reason(), Some("the model declined"));
        assert_eq!(r.outcome(), Some(OutcomeClass::Failure));
    }

    /// Even a refused turn has results to supply, or the next request 400s.
    #[test]
    fn a_refused_turn_still_has_every_tool_call_to_answer() {
        let mut r = run();
        let d = decision(
            Decision::Refused(Refusal::permanent(RefusalKind::Ambiguous { calls: 2 }, "two")),
            Vec::new(),
            &["toolu_1", "toolu_2"],
        );
        r.record_decision(&d, Instant::now());
        assert_eq!(r.pending_tool_results().len(), 2);
    }

    #[test]
    fn lost_framing_drops_the_run_to_low_confidence_rather_than_reporting_an_exit() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1"]), Instant::now());
        assert_eq!(r.confidence(), Confidence::Certain);
        r.record_outcome(&TurnOutcome::FramingLost {
            reason: "no end record".into(),
            text: TurnText::empty(80),
        });
        assert_eq!(r.confidence(), Confidence::Low, "the channels disagreed; say so");
        assert_eq!(r.state(), TaskState::Working, "but the decision still stands");
    }

    #[test]
    fn a_turns_own_text_confidence_lowers_the_runs() {
        let mut r = run();
        r.record_decision(&command(&["toolu_1"]), Instant::now());
        let mut text = TurnText::empty(80);
        text.confidence = Confidence::Medium;
        r.record_outcome(&TurnOutcome::Finished { exit: 0, text, wall: Duration::from_secs(1) });
        assert_eq!(r.confidence(), Confidence::Medium);
    }

    #[test]
    fn a_turn_past_the_stall_deadline_is_stalled_and_says_for_how_long() {
        let mut r = run();
        let t0 = Instant::now();
        r.record_decision(&command(&["toolu_1"]), t0);
        assert!(!r.check_stall(t0 + Duration::from_secs(60)));
        assert!(r.check_stall(t0 + Duration::from_secs(16 * 60)));
        assert_eq!(r.state(), TaskState::Stalled);
        assert!(r.stop_reason().expect("a reason").contains("stalled_after"));
        assert!(!r.check_stall(t0 + Duration::from_secs(17 * 60)), "reported once");
        assert!(!r.state().is_terminal(), "a stalled turn may still end");
    }

    #[test]
    fn a_run_with_no_turn_in_flight_cannot_be_stalled() {
        let mut r = run();
        assert!(!r.check_stall(Instant::now() + Duration::from_secs(86_400)));
        assert_eq!(r.state(), TaskState::Starting);
    }

    #[test]
    fn the_turn_ceiling_refuses_the_turn_and_fails_the_run_naming_the_key() {
        let mut settings = RunSettings::default();
        settings.limits.max_turns = Some(1);
        let mut r = run_with(settings);
        let ledger = {
            let mut l = Ledger::default();
            l.record(TurnSpend::new(artm_provider::Model::Opus55, Usage::default()));
            l
        };
        r.absorb_call(&Ledger::default(), &ledger, Instant::now());
        let stop = r.begin_turn(Instant::now()).expect_err("the ceiling bites");
        assert_eq!(stop.key(), "run.max_turns");
        assert_eq!(r.state(), TaskState::Failed);
        assert_eq!(r.outcome(), Some(OutcomeClass::Failure));
        assert!(r.stop_reason().expect("a reason").contains("run.max_turns"));
    }

    /// `/continue`: a run the turn ceiling stopped is given more turns and
    /// takes the next one with its conversation untouched; one stopped any
    /// other way is refused and says why.
    #[test]
    fn a_run_out_of_turns_can_be_granted_more_and_carries_on() {
        let mut settings = RunSettings::default();
        settings.limits.max_turns = Some(1);
        let mut r = run_with(settings);
        assert!(r.grant_turns(5, Instant::now()).is_err(), "a run that has not stopped");
        let mut l = Ledger::default();
        l.record(TurnSpend::new(artm_provider::Model::Opus55, Usage::default()));
        r.absorb_call(&Ledger::default(), &l, Instant::now());
        let len = r.conversation_len();
        assert!(r.begin_turn(Instant::now()).is_err(), "out of turns");
        assert_eq!(r.state(), TaskState::Failed);

        assert!(r.grant_turns(0, Instant::now()).is_err(), "zero is no grant");
        assert_eq!(r.grant_turns(20, Instant::now()), Ok(21));
        assert_eq!(r.state(), TaskState::Working);
        assert!(r.stop_reason().is_none(), "{:?}", r.stop_reason());
        assert_eq!(r.outcome(), None);
        assert_eq!(r.conversation_len(), len, "nothing replayed or rewound");
        assert!(r.begin_turn(Instant::now()).is_ok(), "and the next turn is taken");

        // Killed by a person is not out of turns.
        let mut killed = run();
        killed.kill("you stopped this agent");
        assert!(killed.grant_turns(5, Instant::now()).is_err());
        // Nor is a run the wall ceiling stopped.
        let mut settings = RunSettings::default();
        settings.limits.max_wall = Some(Duration::ZERO);
        let mut walled = run_with(settings);
        assert!(walled.begin_turn(Instant::now()).is_err());
        let refused = walled.grant_turns(5, Instant::now()).expect_err("not a turn ceiling");
        assert!(refused.contains("run.max_wall"), "{refused}");
    }

    /// The finding: a provider rebuilt by `/key` or a vendor switch starts
    /// with an empty ledger, and the ceiling used to be read off it.
    #[test]
    fn a_rebuilt_provider_does_not_reset_the_runs_spend() {
        let mut settings = RunSettings::default();
        settings.limits.max_turns = Some(2);
        let mut r = run_with(settings);
        for _ in 0..2 {
            // A fresh ledger each time, as a fresh provider has.
            let mut l = Ledger::default();
            l.record_failure();
            r.absorb_call(&Ledger::default(), &l, Instant::now());
        }
        assert_eq!(r.spent(Instant::now()).turns, 2);
        assert!(r.begin_turn(Instant::now()).is_err(), "two calls is two, whichever provider");
    }

    /// Spend is written beside the transcript and a resumed run is seeded from
    /// it: turns, tokens and wall time all carry on rather than restarting.
    #[test]
    fn spend_is_written_down_and_a_resumed_run_carries_it_on() {
        let s = Scratch::new("state-spend");
        let mut r = run();
        r.attach_transcript(
            RunTranscript::begin(&s.0, artm_provider::Model::default(), r.conversation())
                .expect("a transcript"),
        );
        let mut l = Ledger::default();
        l.record(TurnSpend::new(
            artm_provider::Model::Opus55,
            Usage { input_tokens: 300, output_tokens: 20, ..Usage::default() },
        ));
        let later = Instant::now() + Duration::from_secs(90);
        r.absorb_call(&Ledger::default(), &l, later);

        let back = Spent::read(&s.0).expect("readable").expect("written");
        assert_eq!(back.turns, 1);
        assert_eq!(back.tokens, 320);
        assert!(back.elapsed >= Duration::from_secs(90), "{:?}", back.elapsed);

        let mut settings = RunSettings::default();
        settings.limits.max_turns = Some(1);
        let mut resumed = Run::resumed(
            <RunId as artm_core::Key>::from_parts(0, 1),
            settings,
            r.conversation().clone(),
            Vec::new(),
            Instant::now(),
        );
        resumed.seed_spend(back);
        assert!(resumed.spent(Instant::now()).elapsed >= Duration::from_secs(90));
        assert!(resumed.begin_turn(Instant::now()).is_err(), "the budget did not reset");
    }

    /// A refused call with nothing to keep has an empty reply. Recording it as
    /// an assistant message, and answering it with an empty user message, were
    /// both 400s on the next request.
    #[test]
    fn a_refusal_with_no_reply_leaves_no_empty_message_behind() {
        let mut r = run();
        let refused = TurnDecision {
            confidence: Confidence::Certain,
            decision: Decision::Refused(Refusal::transient(
                RefusalKind::Transport { attempts: 3 },
                "529",
            )),
            derivations: Vec::new(),
            stop: StopReason::Unknown("no response".into()),
            description: "unreachable".into(),
            narration: None,
            reply: Vec::new(),
            tool_use_ids: Vec::new(),
            spend: TurnSpend::new(artm_provider::Model::default(), Usage::default()),
            latency: Duration::ZERO,
            request_id: None,
        };
        r.record_decision(&refused, Instant::now());
        r.finish_turn(&[], Some("1 job running")).expect("nothing to send is not an error");
        assert_eq!(r.conversation().len(), 1, "only the task: nothing empty was pushed");
        assert!(r.conversation().validate().is_ok());
        assert!(r.conversation().messages().iter().all(|m| !m.content.is_empty()));
    }

    /// A transcript can end on a model turn with no tool call in it -- a kept
    /// truncated reply, a refusal's text. It is not sendable and owes nothing,
    /// so the resumed run waits for the person rather than sending a prefill.
    #[test]
    fn a_resumed_run_ending_on_a_turn_without_a_tool_call_waits_for_the_person() {
        let mut conversation = Conversation::new(
            SystemPrompt::harness(ToolSet::full(), Budget::default().into()),
            "fix the build",
        );
        conversation.push_assistant(vec![json!({"type": "text", "text": "I was saying"})]);
        let mut r = Run::resumed(
            <RunId as artm_core::Key>::from_parts(0, 1),
            RunSettings::default(),
            conversation,
            Vec::new(),
            Instant::now(),
        );
        assert_eq!(r.state(), TaskState::AwaitingInput);
        assert!(r.question().is_some(), "and says why");
        r.answer("go on", Instant::now()).expect("answerable");
        assert!(r.conversation().validate().is_ok());
    }

    #[test]
    fn a_wall_clock_stop_is_a_timeout_rather_than_a_plain_failure() {
        let mut r = run();
        r.stop_at_limit(LimitStop::Wall {
            elapsed: Duration::from_secs(5),
            max: Duration::from_secs(1),
        });
        assert_eq!(r.outcome(), Some(OutcomeClass::Timeout));
    }

    #[test]
    fn a_run_whose_framing_is_gone_is_unknown_rather_than_a_guess() {
        let mut r = run();
        r.lose_the_thread("the shell closed its terminal");
        assert_eq!(r.state(), TaskState::Unknown);
        assert_eq!(r.confidence(), Confidence::Low);
    }

    #[test]
    fn the_timeline_records_every_state_the_run_asserted_including_repeats() {
        let mut r = run();
        let now = Instant::now();
        r.record_decision(&command(&["a"]), now);
        r.finish_turn(&[ToolResult::ok("a", "ok")], None).expect("closed");
        r.record_decision(&command(&["b"]), now);
        r.finish_turn(&[ToolResult::ok("b", "ok")], None).expect("closed");
        r.record_decision(&done(&["c"]), now);
        assert_eq!(
            r.timeline(),
            [TaskState::Starting, TaskState::Working, TaskState::Working, TaskState::Finished],
            "two working turns are two facts, not one"
        );
        assert_eq!(r.turns(), 3);
    }
}
