//! Reading a run back off disk — the recovering half of [ADR-0040].
//!
//! The writing half has existed since the transcript did: a real run appends
//! every message as it happens, and `Run` holds the writer so there is no code
//! path that grows the conversation and leaves the file behind. Nothing read
//! one back, which made the file evidence and not recovery, and left the whole
//! design resting on a path nobody had walked.
//!
//! Walking it turned up two things that were wrong rather than missing, and
//! both are fixed where they were:
//!
//! 1. **A run killed mid-turn could not be read at all.**
//!    `artm_provider::transcript::read` validated through
//!    `Conversation::restore`, and validation is a *sendability* check — this
//!    model generation rejects a conversation ending on an assistant message
//!    as a prefill. But a suspended run legitimately holds that shape, and a
//!    process killed between the model answering and its tool results being
//!    appended leaves exactly it. So the one case recovery exists for was the
//!    one case the reader refused. It now uses `restore_suspended` and reports
//!    the unanswered `tool_use` ids.
//! 2. **The transcript does not say which tree the commands ran in.** It
//!    records the conversation, the model and the system prompt — everything
//!    the *model* needs — and nothing about the machine. A conversation about
//!    one worktree replayed against another is worse than refusing to resume,
//!    so a run writes [`crate::RunFacts`] beside its transcript and this
//!    refuses to proceed without them.
//!
//! ## Where the discontinuity goes, and why it is not a message
//!
//! ADR-0040: *"a recovered agent has its conversation and a new shell. That is
//! a real discontinuity and the transcript should say where it happened,
//! because an agent that believes it is still in `/tmp/build` is worse than one
//! that knows it was restarted."*
//!
//! It cannot be a message. A restored conversation ends on a user message and
//! roles must alternate, so there is nowhere to append one; and it cannot be
//! merged into the last message either, because `Conversation` is append-only
//! by construction and that property is load-bearing elsewhere.
//!
//! So it goes in the **system prompt's volatile half**, which is where per-run
//! facts already live and which the model reads on the very next turn. The
//! honest limit is that the *file's* header keeps the original volatile text —
//! `RunTranscript::resume` appends and writes no second header — so the
//! discontinuity is in the live run and in the chat, and a later reader of the
//! file alone would not see it. Recorded here rather than left to be
//! discovered.

use std::path::Path;

use artm_core::{Error, Result, RunId};
use artm_provider::conv::{Conversation, SystemPrompt};
use artm_provider::model::Model;

use crate::facts::RunFacts;
use crate::settings::RunSettings;
use crate::state::Run;
use crate::transcript::{self, RunTranscript};

/// A run read back off disk, with what the caller needs to say about it.
#[derive(Debug)]
pub struct Resumed {
    /// The run, suspended or ready, never `Working`.
    pub run: Run,
    /// Where it was working, and on what branch.
    pub facts: RunFacts,
    /// The model its transcript was written against.
    ///
    /// Reported rather than applied: which model the *next* turn asks is the
    /// caller's configuration, and a transcript header is a record of what
    /// happened rather than an instruction about what happens next. A caller
    /// that wants continuity says so.
    pub model: Model,
    /// How many messages came back.
    pub messages: usize,
    /// True when the final record was a partial write and was dropped: the run
    /// lost the turn that was in flight.
    pub dropped_partial_tail: bool,
    /// True when the run owes answers to a call made just before the crash.
    pub owes_an_answer: bool,
}

/// The sentence a recovered agent is told about itself.
///
/// Built here so that every caller says the same thing, and worded for the
/// *model* rather than for the person: it is what stops an agent believing it
/// is still in the directory its last command left it in.
#[must_use]
pub fn discontinuity(facts: &RunFacts) -> String {
    format!(
        "This conversation was interrupted and has been resumed by artm. Your shell is a NEW \
         one: its working directory is {}, nothing you exported or `cd`ed to in the previous \
         shell survives, and any background job you started is gone. The files in that \
         directory are as the previous shell left them. Re-establish anything you need rather \
         than assuming it is still there.",
        facts.worktree.display()
    )
}

/// Read a run directory back into a live [`Run`].
///
/// `Ok(None)` when the directory holds no transcript, which is an absence
/// rather than a failure: a run that never wrote one is not a damaged run.
/// Every other problem is an error naming the file, because resuming on a
/// wrong assumption is the thing this is guarding against.
pub fn resume(
    run_dir: &Path,
    id: RunId,
    settings: RunSettings,
    now: std::time::Instant,
) -> Result<Option<Resumed>> {
    let Some(restored) = transcript::read(run_dir)? else { return Ok(None) };

    let facts = RunFacts::read(run_dir)?.ok_or_else(|| {
        Error::Config(format!(
            "{} has a transcript and no {}, so artm does not know which tree its commands ran \
             in. A conversation about one worktree replayed against another is worse than \
             refusing to resume, so this is refused. The transcript is intact and can be read.",
            run_dir.display(),
            crate::facts::FACTS_FILE
        ))
    })?;

    // The discontinuity goes in the volatile half of the system prompt, which
    // is where per-run facts live and the only place it *can* go. See the
    // module header.
    let original = restored.conversation.system().clone();
    let system = SystemPrompt {
        static_part: original.static_part,
        volatile_part: format!("{}\n\n{}", original.volatile_part, discontinuity(&facts)),
    };
    let messages = restored.conversation.messages().to_vec();
    let count = messages.len();
    let (conversation, pending) =
        Conversation::restore_suspended(system, messages).map_err(Error::Protocol)?;

    let owes_an_answer = !pending.is_empty();
    let mut run = Run::resumed(id, settings, conversation, pending, now);
    // The budget comes back with the conversation. Without it every resume
    // was a fresh one, and a run that crashed and was resumed in a loop never
    // met a ceiling.
    if let Some(spent) = crate::limits::Spent::read(run_dir)? {
        run.seed_spend(spent);
    }
    // Appended to, not begun: a second header would make the file two
    // transcripts in one, and `read` takes the first.
    run.attach_transcript(RunTranscript::resume(run_dir)?);

    Ok(Some(Resumed {
        run,
        facts,
        model: restored.model,
        messages: count,
        dropped_partial_tail: restored.dropped_partial_tail,
        owes_an_answer,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_provider::conv::{Message, ToolSet};
    use artm_shell::Budget;
    use serde_json::json;

    use crate::transcript::tests::Scratch;

    fn settings() -> RunSettings {
        RunSettings::default()
    }

    fn id() -> RunId {
        <RunId as artm_core::Key>::from_parts(0, 1)
    }

    fn system() -> SystemPrompt {
        SystemPrompt::harness(ToolSet::full(), Budget::default().into())
    }

    /// One assistant turn, as the loop records one.
    fn a_turn(id: &str) -> artm_provider::TurnDecision {
        artm_provider::TurnDecision {
            confidence: artm_provider::confidence_for(&[]),
            decision: artm_provider::Decision::Act(artm_shell::TurnIntent::Command {
                command: "cargo test".into(),
                async_after: None,
            }),
            derivations: Vec::new(),
            stop: artm_provider::StopReason::ToolUse,
            description: "a turn".into(),
            narration: None,
            reply: vec![json!({"type": "tool_use", "id": id, "name": "bash", "input": {}})],
            tool_use_ids: vec![id.to_owned()],
            spend: artm_provider::TurnSpend::new(
                artm_provider::Model::default(),
                artm_provider::Usage::default(),
            ),
            latency: std::time::Duration::ZERO,
            request_id: None,
        }
    }

    /// Write a run directory the way a real run leaves one.
    fn write_run(dir: &Path, messages: Vec<Message>) {
        let mut conv = Conversation::new(system(), "fix the build");
        for m in messages {
            conv.push(m);
        }
        let t = RunTranscript::begin(dir, Model::default(), &conv).expect("a transcript");
        drop(t);
        RunFacts::new(dir.join("wt"), "artm/fix".to_owned(), true).write(dir).expect("facts");
    }

    /// The ordinary case: the process died between turns, so the conversation
    /// is complete and the run comes back ready rather than owing anything.
    #[test]
    fn a_run_that_died_between_turns_comes_back_ready_and_not_working() {
        let s = Scratch::new("resume-between");
        write_run(&s.0, Vec::new());

        let r = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect("readable")
            .expect("a transcript is there");
        assert!(!r.owes_an_answer);
        assert_ne!(r.run.state(), artm_core::TaskState::Working, "nothing is working on it");
        assert_eq!(r.run.state(), artm_core::TaskState::Starting);
        assert_eq!(r.messages, 1);
        assert_eq!(r.facts.branch, "artm/fix");
        assert!(r.run.conversation().validate().is_ok(), "and it can be sent as it stands");
    }

    /// The case recovery exists for: killed mid-turn, so the question the model
    /// asked a moment earlier survives and the person's next message answers
    /// it.
    #[test]
    fn a_run_that_died_mid_turn_comes_back_owing_an_answer() {
        let s = Scratch::new("resume-mid");
        write_run(
            &s.0,
            vec![Message::assistant(vec![json!({
                "type": "tool_use", "id": "toolu_9", "name": "ask_user",
                "input": {"question": "May I force-push?"}
            })])],
        );

        let mut r = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect("readable")
            .expect("present");
        assert!(r.owes_an_answer);
        assert_eq!(r.run.state(), artm_core::TaskState::AwaitingInput);
        assert_eq!(r.run.pending_tool_results(), ["toolu_9"]);

        r.run.answer("yes", std::time::Instant::now()).expect("answered");
        let last = r.run.conversation().messages().last().expect("a message");
        assert_eq!(last.content[0]["tool_use_id"], "toolu_9");
        assert!(r.run.conversation().validate().is_ok());
    }

    /// The model is told what happened to it, in the one place it can be told.
    #[test]
    fn the_model_is_told_its_shell_is_new() {
        let s = Scratch::new("resume-note");
        write_run(&s.0, Vec::new());
        let r = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect("readable")
            .expect("present");
        let volatile = &r.run.conversation().system().volatile_part;
        assert!(volatile.contains("NEW"), "{volatile}");
        assert!(volatile.contains(&r.facts.worktree.display().to_string()), "{volatile}");
        // And the contract half is untouched, so the cached prefix still hits.
        assert_eq!(
            r.run.conversation().system().static_part,
            system().static_part,
            "the static half must not move, or every resumed run pays a cache miss"
        );
    }

    /// A transcript with no facts beside it is refused rather than resumed into
    /// whatever directory the caller happens to be in.
    #[test]
    fn a_transcript_without_its_facts_is_refused_with_the_reason() {
        let s = Scratch::new("resume-nofacts");
        let conv = Conversation::new(system(), "fix the build");
        drop(RunTranscript::begin(&s.0, Model::default(), &conv).expect("a transcript"));

        let e = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect_err("no facts, no resume");
        let msg = e.to_string();
        assert!(msg.contains("run.json"), "{msg}");
        assert!(msg.contains("which tree"), "it must say what is at stake: {msg}");
        assert!(msg.contains("transcript is intact"), "and that nothing was lost: {msg}");
    }

    /// A directory with no transcript is an absence, not a failure.
    #[test]
    fn a_directory_with_no_transcript_resumes_to_nothing() {
        let s = Scratch::new("resume-empty");
        assert!(
            resume(&s.0, id(), settings(), std::time::Instant::now())
                .expect("not an error")
                .is_none()
        );
    }

    /// Resuming appends to the transcript rather than starting a second one:
    /// a file with two headers is two transcripts, and `read` takes the first.
    #[test]
    fn resuming_appends_to_the_same_transcript() {
        let s = Scratch::new("resume-append");
        write_run(&s.0, Vec::new());
        let mut r = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect("readable")
            .expect("present");
        // One more turn after the resume, through the path the loop uses, so
        // the file has something new in it.
        r.run.record_decision(&a_turn("toolu_1"), std::time::Instant::now());
        drop(r);

        assert!(!s.0.join("conversation.1.jsonl").exists(), "nothing was rotated");
        let again = resume(&s.0, id(), settings(), std::time::Instant::now())
            .expect("readable")
            .expect("present");
        assert!(again.messages > 1, "the turn taken after the resume is in the file too");
    }

    /// A resumed run's ceilings count what it spent before the restart.
    #[test]
    fn resuming_carries_the_runs_spend_on() {
        let s = Scratch::new("resume-spend");
        write_run(&s.0, Vec::new());
        crate::limits::Spent { turns: 5, elapsed: std::time::Duration::from_secs(60), tokens: 77 }
            .write(&s.0)
            .expect("spend");
        let mut cfg = settings();
        cfg.limits.max_turns = Some(5);
        let mut r =
            resume(&s.0, id(), cfg, std::time::Instant::now()).expect("readable").expect("present");
        let spent = r.run.spent(std::time::Instant::now());
        assert_eq!(spent.turns, 5);
        assert_eq!(spent.tokens, 77);
        assert!(spent.elapsed >= std::time::Duration::from_secs(60));
        assert!(r.run.begin_turn(std::time::Instant::now()).is_err(), "no fresh budget");
    }
}
