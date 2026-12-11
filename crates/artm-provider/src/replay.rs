//! A provider that answers from a recording. No network, ever.
//!
//! The house pattern: `artm-pty` has `MockSupervisor`, `artm-shell` replays a
//! recorded transcript through a fake shell, and this is the same seam one
//! layer up. A [`ReplayProvider`] is handed a list of [`Recording`]s and hands
//! them back in order, through exactly the code path the real backend uses —
//! the SSE decoder, the assembler, [`crate::interpret::interpret`], the retry
//! rails — so what is under test is the decision logic and not a parallel
//! implementation of it.
//!
//! Two things it deliberately does *not* do. It does not stub `interpret`: a
//! recording is bytes, and the bytes go through the real decoder. And it does
//! not fake a clock. Retry waits come back as a count on
//! [`ReplayProvider::waited`] rather than as a sleep, so a test for the retry
//! rails takes microseconds and a test that forgot to assert on them fails
//! loudly rather than hanging.

use std::time::Duration;

use artm_core::{Error, Result};
use serde_json::Value;

use crate::cost::{Ledger, TurnSpend, Usage};
use crate::decision::{Decision, Refusal, StopReason, TurnDecision, confidence_for};
use crate::interpret::{CallFacts, interpret};
use crate::model::{Effort, Model};
use crate::provider::{Provider, TurnFuture, TurnPrompt};
use crate::retry::{Attempt, RetryPolicy, WireFailure, classify};
use crate::sse::{Assembler, MessagesResponse, SseDecoder};

/// One canned answer.
#[derive(Debug, Clone)]
pub enum Recording {
    /// An SSE transcript, exactly as the wire would deliver it. The most
    /// faithful form, and the one to record from a real call.
    Stream(String),
    /// A complete response body. Easier to write by hand, and proven
    /// equivalent to the streamed form by
    /// `a_recorded_json_body_and_its_stream_assemble_to_the_same_response`.
    Body(Value),
    /// A failure, handed straight to the retry rails.
    Failure(WireFailure),
}

impl Recording {
    /// Decode to a response, or to the failure that stands in its place.
    ///
    /// Public because a test that records a fixture wants to check the fixture
    /// decodes before it blames the decision logic — a malformed recording and
    /// a wrong decision look identical from the far end of a run.
    pub fn response(&self) -> std::result::Result<MessagesResponse, WireFailure> {
        match self {
            Self::Stream(text) => {
                let mut decoder = SseDecoder::new();
                let mut assembler = Assembler::new();
                // One chunk, because the chunk-boundary behaviour is tested
                // exhaustively in `crate::sse` and does not need repeating at
                // every call site.
                for event in decoder.feed(text.as_bytes()) {
                    assembler.push(&event)?;
                }
                assembler.finish()
            }
            Self::Body(v) => MessagesResponse::from_json(v),
            Self::Failure(f) => Err(f.clone()),
        }
    }
}

/// A provider that reads from a script.
#[derive(Debug)]
pub struct ReplayProvider {
    model: Model,
    effort: Effort,
    script: std::collections::VecDeque<Recording>,
    ledger: Ledger,
    retry: RetryPolicy,
    /// Every wait the retry rails asked for, in order, instead of sleeping.
    waits: Vec<Duration>,
    /// Prompts as they were sent, so a test can assert on what artm asked.
    sent: Vec<Value>,
    max_tokens: u32,
}

impl ReplayProvider {
    /// A provider that will answer with `script`, in order.
    #[must_use]
    pub fn new(model: Model, script: Vec<Recording>) -> Self {
        Self {
            model,
            effort: model.default_effort(),
            script: script.into(),
            ledger: Ledger::default(),
            retry: RetryPolicy::default(),
            waits: Vec::new(),
            sent: Vec::new(),
            max_tokens: 32_000,
        }
    }

    /// Replace the retry policy, for a test about the rails.
    #[must_use]
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// The waits the rails asked for, which a real provider would have slept.
    #[must_use]
    pub fn waited(&self) -> &[Duration] {
        &self.waits
    }

    /// The request bodies artm built, in order.
    #[must_use]
    pub fn sent(&self) -> &[Value] {
        &self.sent
    }

    /// Recordings not yet consumed.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.script.len()
    }

    fn refused(&self, refusal: Refusal) -> TurnDecision {
        let description = refusal.kind.label();
        TurnDecision {
            decision: Decision::Refused(refusal),
            confidence: confidence_for(&[]),
            derivations: Vec::new(),
            stop: StopReason::Unknown("no response".into()),
            description,
            narration: None,
            reply: Vec::new(),
            tool_use_ids: Vec::new(),
            spend: TurnSpend::new(self.model, Usage::default()),
            latency: Duration::ZERO,
            request_id: None,
        }
    }

    fn run_turn(&mut self, prompt: &TurnPrompt<'_>) -> Result<TurnDecision> {
        prompt.conversation.validate().map_err(Error::Protocol)?;
        self.sent.push(serde_json::json!({
            "messages": prompt.conversation.render_messages(),
            "system": prompt.conversation.system().render(self.model, prompt.tools),
            "tools": prompt.tools.render(),
        }));

        let mut attempt = 1;
        loop {
            let Some(recording) = self.script.pop_front() else {
                // The one path that is an error rather than a refusal: the test
                // is wrong, not the run.
                return Err(Error::Unsupported(
                    "the replay provider's script is exhausted: the run asked for more turns \
                     than were recorded"
                        .into(),
                ));
            };

            let failure = match recording.response() {
                Ok(response) => {
                    let facts = CallFacts { max_tokens: self.max_tokens, ..CallFacts::default() };
                    match interpret(&response, prompt.tools, self.model, prompt.policy, &facts) {
                        Ok(decision) => {
                            self.ledger.record(decision.spend);
                            return Ok(decision);
                        }
                        Err(failure) => {
                            self.ledger.record(TurnSpend::new(self.model, response.usage));
                            failure
                        }
                    }
                }
                Err(failure) => {
                    self.ledger.record_failure();
                    failure
                }
            };

            match classify(&failure, attempt, self.retry, 0) {
                Attempt::Retry { after } => {
                    self.waits.push(after);
                    attempt += 1;
                }
                Attempt::GiveUp(refusal) => return Ok(self.refused(refusal)),
                Attempt::Fatal(_) => return Err(failure.into_error()),
            }
        }
    }
}

impl Provider for ReplayProvider {
    fn name(&self) -> &'static str {
        "replay"
    }

    fn model(&self) -> Model {
        self.model
    }

    fn effort(&self) -> Effort {
        self.effort
    }

    fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn turn<'a>(&'a mut self, prompt: &'a TurnPrompt<'a>) -> TurnFuture<'a> {
        // Synchronous work in an async signature. That is the honest shape: the
        // decision logic has no I/O in it, and the only reason `turn` is async
        // at all is that the real backend waits on a socket.
        Box::pin(std::future::ready(self.run_turn(prompt)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conv::{BASH_TOOL, Conversation, Message, OutputBrief, SystemPrompt, ToolSet};
    use crate::provider::block_on;
    use artm_core::{Confidence, TaskState};
    use artm_shell::{Budget, TurnIntent};
    use serde_json::json;

    fn convo() -> Conversation {
        let brief: OutputBrief = Budget::default().into();
        Conversation::new(SystemPrompt::harness(ToolSet::full(), brief), "fix the build")
    }

    fn body(content: Value, stop: &str, usage: Value) -> Recording {
        Recording::Body(json!({
            "id": "msg_1",
            "model": "claude-opus-5-5",
            "stop_reason": stop,
            "content": content,
            "usage": usage,
        }))
    }

    /// A turn with the sentence the model is asked to write before a tool call,
    /// so the roster description is observed rather than derived.
    fn bash_call(command: &str) -> Value {
        json!([
            { "type": "text", "text": format!("Running `{command}`.") },
            {
                "type": "tool_use", "id": "toolu_1", "name": BASH_TOOL,
                "input": { "command": command }
            }
        ])
    }

    fn usage() -> Value {
        json!({ "input_tokens": 1_000, "output_tokens": 100 })
    }

    /// The one test that drives the trait itself, on the runtime artmd uses: a
    /// current-thread scheduler with a `LocalSet`, which is the only shape a
    /// `!Send` future runs under.
    #[test]
    fn the_trait_drives_to_a_decision_on_a_current_thread_runtime_with_no_network() {
        let c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![body(bash_call("cargo test"), "tool_use", usage())],
        );
        let prompt = TurnPrompt::new(&c);
        let d = block_on(p.turn(&prompt)).expect("a recorded turn");
        assert_eq!(d.task_state(), TaskState::Working);
        assert_eq!(d.confidence, Confidence::Certain);
        assert_eq!(p.name(), "replay");
        assert_eq!(p.model(), Model::Opus55);
        assert_eq!(p.effort(), Effort::Medium);
    }

    /// A whole run, replayed: work, work, ask, finish. This is the timeline the
    /// old classifier had twenty-four rules to approximate.
    #[test]
    fn a_recorded_run_produces_the_expected_state_timeline() {
        let mut c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![
                body(bash_call("cargo build"), "tool_use", usage()),
                body(bash_call("cargo test"), "tool_use", usage()),
                body(
                    json!([{
                        "type": "tool_use", "id": "toolu_2", "name": "ask_user",
                        "input": { "question": "Should I bump the minor version?" }
                    }]),
                    "tool_use",
                    usage(),
                ),
                body(
                    json!([{
                        "type": "tool_use", "id": "toolu_3", "name": "finish",
                        "input": { "summary": "Build and tests green." }
                    }]),
                    "tool_use",
                    usage(),
                ),
            ],
        );

        let mut timeline = Vec::new();
        for answer in ["ok", "ok", "yes", "thanks"] {
            let d = {
                let prompt = TurnPrompt::new(&c);
                block_on(p.turn(&prompt)).expect("a recorded turn")
            };
            timeline.push(d.task_state());
            c.push_assistant(d.reply.clone());
            if let Some(id) = d.tool_use_id() {
                c.push(Message::tool_result(id, answer, false));
            } else {
                c.push(Message::user_text(answer));
            }
        }

        assert_eq!(
            timeline,
            vec![
                TaskState::Working,
                TaskState::Working,
                TaskState::AwaitingInput,
                TaskState::Finished
            ]
        );
        assert_eq!(p.ledger().turns, 4);
        // 4 turns at 1000 in / 100 out on Opus 5.5:
        // 4 * (1000*4000 + 100*20000) = 4 * 6_000_000
        assert_eq!(p.ledger().cost.nanodollars(), 24_000_000);
        assert_eq!(p.remaining(), 0);
    }

    /// Every turn after the first must read its prefix from cache, or a long
    /// run costs several times what it should.
    #[test]
    fn every_turn_after_the_first_carries_both_cache_breakpoints() {
        let mut c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![
                body(bash_call("a"), "tool_use", usage()),
                body(bash_call("b"), "tool_use", usage()),
                body(bash_call("c"), "tool_use", usage()),
            ],
        );
        for _ in 0..3 {
            let d = {
                let prompt = TurnPrompt::new(&c);
                block_on(p.turn(&prompt)).expect("turn")
            };
            c.push_assistant(d.reply.clone());
            c.push(Message::tool_result(d.tool_use_id().unwrap(), "out", false));
        }
        let third = &p.sent()[2];
        assert!(third["system"][0].get("cache_control").is_some(), "the static prefix");
        let marked = third["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["content"]
                    .as_array()
                    .is_some_and(|b| b.iter().any(|blk| blk.get("cache_control").is_some()))
            })
            .count();
        assert_eq!(marked, 1, "exactly one sliding breakpoint in the messages");
    }

    #[test]
    fn a_retryable_failure_is_retried_and_then_the_recorded_turn_is_taken() {
        let c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![
                Recording::Failure(WireFailure::Status {
                    code: 529,
                    kind: Some("overloaded_error".into()),
                    error_code: None,
                    retry_after: None,
                    message: "Overloaded".into(),
                }),
                body(bash_call("cargo test"), "tool_use", usage()),
            ],
        );
        let prompt = TurnPrompt::new(&c);
        let d = block_on(p.turn(&prompt)).expect("the retry succeeds");
        assert_eq!(d.task_state(), TaskState::Working);
        assert_eq!(p.waited().len(), 1, "one backoff was asked for");
        assert_eq!(p.ledger().failed_turns, 1, "the failed call is counted apart from the turn");
        assert_eq!(p.ledger().turns, 1);
    }

    #[test]
    fn a_failure_that_outlasts_the_retries_becomes_a_failed_turn_with_a_reason() {
        let c = convo();
        let overloaded = Recording::Failure(WireFailure::Status {
            code: 529,
            kind: Some("overloaded_error".into()),
            error_code: None,
            retry_after: None,
            message: "Overloaded".into(),
        });
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![overloaded.clone(), overloaded.clone(), overloaded],
        )
        .with_retry(RetryPolicy { max_attempts: 3, ..RetryPolicy::default() });
        let prompt = TurnPrompt::new(&c);
        let d = block_on(p.turn(&prompt)).expect("a provider failure is never an error here");
        assert_eq!(d.task_state(), TaskState::Failed, "reportable as a state, not a panic");
        let Decision::Refused(r) = &d.decision else { panic!("{:?}", d.decision) };
        assert!(r.reason.contains("529"), "{}", r.reason);
        assert_eq!(p.waited().len(), 2, "two waits, then the cap");
    }

    /// A misconfiguration stops the run rather than recording a failed turn.
    #[test]
    fn a_misconfiguration_is_an_error_rather_than_a_failed_turn() {
        let c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![Recording::Failure(WireFailure::Status {
                code: 401,
                kind: Some("authentication_error".into()),
                error_code: None,
                retry_after: None,
                message: "invalid x-api-key".into(),
            })],
        );
        let prompt = TurnPrompt::new(&c);
        let e = block_on(p.turn(&prompt)).expect_err("a bad credential stops the run");
        assert!(matches!(e, Error::Config(_)), "{e:?}");
        assert!(p.waited().is_empty(), "a 401 is never retried");
    }

    /// An unfinished path returns `Unsupported` naming what is missing, rather
    /// than panicking.
    #[test]
    fn an_exhausted_script_is_unsupported_and_says_what_ran_out() {
        let c = convo();
        let mut p = ReplayProvider::new(Model::Opus55, Vec::new());
        let prompt = TurnPrompt::new(&c);
        let e = block_on(p.turn(&prompt)).expect_err("nothing recorded");
        assert!(matches!(e, Error::Unsupported(_)), "{e:?}");
        assert!(e.to_string().contains("script is exhausted"), "{e}");
    }

    #[test]
    fn a_recorded_sse_stream_and_a_recorded_body_decide_the_same_thing() {
        let stream = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":1000,"output_tokens":1}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"cargo test\"}"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            "event: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":100}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        );
        let c = convo();
        let mut streamed =
            ReplayProvider::new(Model::Opus55, vec![Recording::Stream(stream.into())]);
        let mut parsed = ReplayProvider::new(
            Model::Opus55,
            vec![body(bash_call("cargo test"), "tool_use", usage())],
        );
        let a = {
            let prompt = TurnPrompt::new(&c);
            block_on(streamed.turn(&prompt)).expect("streamed")
        };
        let b = {
            let prompt = TurnPrompt::new(&c);
            block_on(parsed.turn(&prompt)).expect("parsed")
        };
        assert_eq!(a.decision, b.decision);
        assert_eq!(
            a.decision,
            Decision::Act(TurnIntent::Command { command: "cargo test".into(), async_after: None })
        );
        assert_eq!(a.spend.cost, b.spend.cost);
    }

    #[test]
    fn a_refused_turn_still_names_every_tool_call_that_needs_an_answer() {
        let c = convo();
        let mut p = ReplayProvider::new(
            Model::Opus55,
            vec![body(
                json!([
                    {"type": "tool_use", "id": "toolu_a", "name": "bash", "input": {"command": "ls"}},
                    {"type": "tool_use", "id": "toolu_b", "name": "finish", "input": {"summary": "x"}}
                ]),
                "tool_use",
                usage(),
            )],
        );
        let prompt = TurnPrompt::new(&c);
        let d = block_on(p.turn(&prompt)).expect("ambiguity is reportable");
        assert_eq!(d.task_state(), TaskState::Failed);
        assert_eq!(d.tool_use_ids, vec!["toolu_a".to_string(), "toolu_b".to_string()]);
    }
}
