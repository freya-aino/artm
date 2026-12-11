//! A recorded run, replayed through the real decoder and the real interpreter.
//!
//! `artm-pty` has `MockSupervisor`; `artm-shell` replays a recorded shell
//! session through a fake shell; this replays a recorded *model* through a
//! `ReplayProvider`. No network, no fixture server, no mocked HTTP client —
//! the fixture is the bytes an SSE stream delivers, and they go through
//! `SseDecoder`, `Assembler` and `interpret` exactly as a live call's would.
//!
//! The fixture lives on disk rather than in a `const` so it is reviewable as a
//! transcript, and so that re-recording it is a file edit rather than a code
//! change. `tests/fixtures/agent-run.sse` documents its own format.
//!
//! What this suite is for, over and above the unit tests: it is the only place
//! the whole chain runs in order — conversation, request, stream, decision,
//! append, repeat — and therefore the only place that would catch a mistake in
//! how the pieces are *wired*, as opposed to how each behaves.

use std::time::Duration;

use artm_core::{Confidence, TaskState};
use artm_provider::{
    Conversation, Decision, Message, Model, OutputBrief, Provider, Recording, ReplayProvider,
    SystemPrompt, ToolSet, TurnPrompt,
};
use artm_shell::{Budget, TurnIntent};

const FIXTURE: &str = include_str!("fixtures/agent-run.sse");

/// Split the fixture into one SSE transcript per turn, stripping comments.
fn recordings() -> Vec<Recording> {
    let mut turns: Vec<String> = Vec::new();
    for line in FIXTURE.lines() {
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with("=== turn") {
            turns.push(String::new());
            continue;
        }
        if let Some(current) = turns.last_mut() {
            current.push_str(line);
            current.push('\n');
        }
    }
    // Each turn gets a terminating blank line. `lines()` discards the file's
    // own trailing newline, and an SSE frame is not a frame until a blank line
    // closes it -- which is exactly the truncated-stream failure, arriving here
    // as a property of the test harness rather than of the wire.
    turns.into_iter().map(|mut t| {
        t.push('\n');
        Recording::Stream(t)
    }).collect()
}

fn conversation() -> Conversation {
    let brief: OutputBrief = Budget::default().into();
    Conversation::new(
        SystemPrompt::harness(ToolSet::full(), brief)
            .with_volatile("Working directory: /home/fey/Programming/artm"),
        "artm-grid's tests are failing. Find out why and fix it.",
    )
}

/// Drive a provider future on the runtime artmd uses: a current-thread
/// scheduler with a `LocalSet`, which is the only shape a `!Send` future runs
/// under.
fn block_on<T>(fut: impl std::future::Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime");
    tokio::task::LocalSet::new().block_on(&rt, fut)
}

/// One answer per recorded turn. The answers stand in for what artm-shell
/// would have produced.
const ANSWERS: [&str; 5] = [
    "   Compiling artm-grid v0.0.1\n    Finished dev profile\n",
    "test scrollback::tests::rle_runs_merge ... FAILED\n\ntest result: FAILED. 1 failed\n",
    "Revert the default.",
    "[master 1a2b3c4] Revert \"Change Limits::default\"\n",
    "Thanks.",
];

/// Run the whole fixture and return the state at each turn.
fn run() -> (Vec<(TaskState, Confidence, String)>, ReplayProvider) {
    let mut convo = conversation();
    let mut provider = ReplayProvider::new(Model::Opus55, recordings());
    let mut timeline = Vec::new();

    for answer in ANSWERS {
        let decision = {
            let prompt = TurnPrompt::new(&convo);
            block_on(provider.turn(&prompt)).expect("a recorded turn decides something")
        };
        timeline.push((
            decision.task_state(),
            decision.confidence,
            decision.description.clone(),
        ));
        // Append-only: the assistant turn goes back verbatim, and every tool
        // call it contains gets a result.
        convo.push_assistant(decision.reply.clone());
        match decision.tool_use_id() {
            Some(id) => convo.push(Message::tool_result(id, answer, false)),
            None => convo.push(Message::user_text(answer)),
        }
        convo.validate().expect("the conversation stays well-formed");
    }
    (timeline, provider)
}

/// Checked before anything else, because a malformed recording and a wrong
/// decision look identical from the far end of a run.
#[test]
fn the_fixture_holds_five_complete_turns_that_decode() {
    let recordings = recordings();
    assert_eq!(recordings.len(), 5, "the fixture splits into five turns");
    for (i, r) in recordings.iter().enumerate() {
        let response = r
            .response()
            .unwrap_or_else(|e| panic!("turn {} does not decode: {e:?}", i + 1));
        assert_eq!(response.model, "claude-opus-5-5", "turn {}", i + 1);
        assert!(!response.content.is_empty(), "turn {} has no content", i + 1);
    }
}

#[test]
fn the_recorded_run_produces_the_expected_state_timeline() {
    let (timeline, provider) = run();
    let states: Vec<TaskState> = timeline.iter().map(|(s, _, _)| *s).collect();
    assert_eq!(
        states,
        vec![
            TaskState::Working,
            TaskState::Working,
            TaskState::AwaitingInput,
            TaskState::Working,
            TaskState::Finished,
        ]
    );
    assert_eq!(provider.remaining(), 0, "the whole fixture was consumed");
    assert_eq!(provider.ledger().turns, 5);
    assert_eq!(provider.ledger().failed_turns, 0);
}

/// The claim the pivot was made for: the state the product exists to surface is
/// a structured fact, with no rule, no debounce and no flap guard behind it.
#[test]
fn awaiting_input_arrives_at_certain_confidence_with_nothing_derived() {
    let (timeline, _) = run();
    let (state, confidence, description) = &timeline[2];
    assert_eq!(*state, TaskState::AwaitingInput);
    assert_eq!(*confidence, Confidence::Certain);
    assert!(
        description.starts_with("The scrollback test fails because Limits::default changed"),
        "{description}"
    );
    assert!(description.ends_with('…'), "a roster line is clipped, not wrapped: {description}");
}

/// The one turn in the fixture with no narration. The decision is still
/// certain in substance, but the roster line had to be derived, and the
/// confidence says so rather than hiding it.
#[test]
fn a_turn_with_no_narration_reports_a_derived_description_at_lower_confidence() {
    let (timeline, _) = run();
    let (state, confidence, description) = &timeline[3];
    assert_eq!(*state, TaskState::Working);
    assert_eq!(*confidence, Confidence::Medium);
    assert_eq!(description, "git revert --no-edit HEAD");

    // Every other turn in the run had a sentence, and so is certain.
    for (i, (_, c, _)) in timeline.iter().enumerate() {
        if i != 3 {
            assert_eq!(*c, Confidence::Certain, "turn {}", i + 1);
        }
    }
}

#[test]
fn the_finishing_turn_is_not_terminal_because_the_run_can_be_answered() {
    let (timeline, _) = run();
    let (state, _, _) = &timeline[4];
    assert_eq!(*state, TaskState::Finished);
    assert!(!state.is_terminal(), "answering a finished run puts it back to work");
    assert!(!state.needs_attention(), "a finished run is not a problem");
}

/// Cost comes out of the fixture's own `usage` objects, summed per turn. The
/// numbers below are the fixture's, worked by hand, so a change to the pricing
/// table or to the summation shows up here as a wrong total rather than as a
/// plausible one.
#[test]
fn the_ledger_reports_what_the_fixture_said_it_spent_and_not_an_estimate() {
    let (_, provider) = run();
    let ledger = provider.ledger();
    // input: 1840 + 260 + 430 + 120 + 150 = 2800
    // output: 42 + 55 + 310 + 28 + 64 = 499
    // cache writes: 1840
    // cache reads: 0 + 0 + 1840 + 2300 + 2500 = 6640
    assert_eq!(ledger.usage.input_tokens, 2_800);
    assert_eq!(ledger.usage.output_tokens, 499);
    assert_eq!(ledger.usage.cache_creation_input_tokens, 1_840);
    assert_eq!(ledger.usage.cache_read_input_tokens, 6_640);
    assert_eq!(ledger.usage.prompt_tokens(), 11_280);

    // Opus 5.5: 4000 / 20000 / 200 nanodollars per token, writes at 1.25x.
    //   11_200_000 + 9_980_000 + 9_200_000 + 1_328_000 = 31_708_000
    let expected = 2_800 * 4_000 + 499 * 20_000 + 1_840 * 5_000 + 6_640 * 200;
    assert_eq!(expected, 31_708_000, "the arithmetic above, spelled out");
    assert_eq!(ledger.cost.nanodollars(), expected);
    assert_eq!(ledger.cost.to_string(), "$0.0317");
    assert_eq!(ledger.usage.cache_hit_percent(), Some(58));
}

/// A signed thinking block has to come back byte-identical or the next request
/// is a 400 about a block bound to a different conversation. The fixture has
/// one; this is where it is checked end to end.
#[test]
fn a_thinking_block_survives_the_whole_round_trip_unchanged() {
    let mut convo = conversation();
    let mut provider = ReplayProvider::new(Model::Opus55, recordings());
    let mut seen = None;
    for answer in ANSWERS {
        let decision = {
            let prompt = TurnPrompt::new(&convo);
            block_on(provider.turn(&prompt)).expect("turn")
        };
        for block in &decision.reply {
            if block.get("type").and_then(serde_json::Value::as_str) == Some("thinking") {
                seen = block.get("signature").and_then(serde_json::Value::as_str).map(String::from);
            }
        }
        convo.push_assistant(decision.reply.clone());
        match decision.tool_use_id() {
            Some(id) => convo.push(Message::tool_result(id, answer, false)),
            None => convo.push(Message::user_text(answer)),
        }
    }
    assert_eq!(seen.as_deref(), Some("EXAMPLE_SIGNATURE_NOT_FROM_A_REAL_CALL"));

    // And it is still there, unmodified, in the conversation that would be
    // sent next.
    let rendered = convo.render_messages();
    let found = rendered.iter().any(|m| {
        m["content"].as_array().is_some_and(|blocks| {
            blocks.iter().any(|b| {
                b["type"] == "thinking" && b["signature"] == "EXAMPLE_SIGNATURE_NOT_FROM_A_REAL_CALL"
            })
        })
    });
    assert!(found, "the signed block must still be in the transcript");
}

#[test]
fn every_command_in_the_run_reaches_the_shell_as_a_turn_request() {
    let (_, _) = run();
    let mut convo = conversation();
    let mut provider = ReplayProvider::new(Model::Opus55, recordings());
    let mut commands = Vec::new();
    for answer in ANSWERS {
        let decision = {
            let prompt = TurnPrompt::new(&convo);
            block_on(provider.turn(&prompt)).expect("turn")
        };
        if let Some(request) = decision.into_request(Budget::default()) {
            let TurnIntent::Command { command, async_after } = &request.intent else {
                panic!("into_request only ever yields a command");
            };
            assert_eq!(*async_after, None, "async_after is artm's knob, not the model's");
            assert!(!request.description.is_empty(), "the roster always has a line");
            commands.push(command.clone());
        } else {
            assert!(
                !matches!(decision.decision, Decision::Act(TurnIntent::Command { .. })),
                "a command must always produce a request"
            );
        }
        convo.push_assistant(decision.reply.clone());
        match decision.tool_use_id() {
            Some(id) => convo.push(Message::tool_result(id, answer, false)),
            None => convo.push(Message::user_text(answer)),
        }
    }
    assert_eq!(
        commands,
        vec![
            "cargo build 2>&1 | tail -n 40",
            "cargo test -p artm-grid 2>&1 | tail -n 60",
            "git revert --no-edit HEAD",
        ]
    );
}

/// Turn one writes the cached prefix; every turn after it must read one, or a
/// long run costs several times what it should. The fixture's own usage numbers
/// say so, and this asserts the request artm builds is shaped to allow it.
#[test]
fn the_cached_prefix_is_byte_identical_on_every_turn_of_the_run() {
    let mut convo = conversation();
    let mut provider = ReplayProvider::new(Model::Opus55, recordings());
    for answer in ANSWERS {
        let decision = {
            let prompt = TurnPrompt::new(&convo);
            block_on(provider.turn(&prompt)).expect("turn")
        };
        convo.push_assistant(decision.reply.clone());
        match decision.tool_use_id() {
            Some(id) => convo.push(Message::tool_result(id, answer, false)),
            None => convo.push(Message::user_text(answer)),
        }
    }
    let sent = provider.sent();
    assert_eq!(sent.len(), 5);
    let first = &sent[0];
    for (i, body) in sent.iter().enumerate() {
        assert_eq!(body["tools"], first["tools"], "turn {}: the tool list moved", i + 1);
        assert_eq!(body["system"][0], first["system"][0], "turn {}: the prefix moved", i + 1);
        assert!(
            body["system"][0].get("cache_control").is_some(),
            "turn {}: the prefix carries no breakpoint",
            i + 1
        );
    }
    // The volatile half changes nothing about the cached prefix.
    assert!(first["system"][1]["text"].as_str().unwrap().contains("Working directory"));
    assert!(first["system"][1].get("cache_control").is_none());
}

/// A run that goes past its recording is the test being wrong, and it says so
/// rather than panicking or hanging.
#[test]
fn asking_for_more_turns_than_were_recorded_is_unsupported_and_says_so() {
    let mut convo = conversation();
    let mut provider = ReplayProvider::new(Model::Opus55, vec![recordings().remove(0)]);
    let decision = {
        let prompt = TurnPrompt::new(&convo);
        block_on(provider.turn(&prompt)).expect("the one recorded turn")
    };
    convo.push_assistant(decision.reply.clone());
    convo.push(Message::tool_result(decision.tool_use_id().unwrap(), "ok", false));

    let prompt = TurnPrompt::new(&convo);
    let error = block_on(provider.turn(&prompt)).expect_err("nothing is left to replay");
    assert!(error.to_string().contains("unsupported"), "{error}");
    assert!(error.to_string().contains("exhausted"), "{error}");
}

/// A sanity bound rather than a benchmark: the whole run decides in well under
/// a millisecond, which is what "no runtime and no network" buys and what makes
/// it reasonable to replay the fixture in six separate tests.
#[test]
fn the_whole_recorded_run_replays_without_any_io_at_all() {
    let started = std::time::Instant::now();
    let (timeline, provider) = run();
    assert_eq!(timeline.len(), 5);
    assert!(provider.waited().is_empty(), "nothing in the fixture needed a retry");
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "a replayed run must not be waiting on anything: {:?}",
        started.elapsed()
    );
}
