//! From a response to a decision: the part that used to be a regex.
//!
//! [`interpret`] is a pure function of a [`MessagesResponse`]. No clock, no
//! network, no state, nothing to tune — which is what makes the whole of the
//! old classifier's job testable from a recorded fixture, and what makes a
//! `TaskState` reproducible rather than dependent on when you looked.
//!
//! The rails, in order. Each one is a test name.
//!
//! 1. **The stop reason is read before any content.** A refusal and a finished
//!    turn are both HTTP 200, and a turn cut off at `max_tokens` can carry a
//!    tool call that parses perfectly and is nevertheless half a command.
//! 2. **A refusal is a refusal**, with its category, and is not retried.
//! 3. **A truncation is handed back to the retry rails**, not turned into a
//!    decision, because whether to raise the ceiling is the caller's call.
//! 4. **Exactly one decision tool call.** Zero and two are both failures, and
//!    two is a failure rather than a vote.
//! 5. **A text-only turn is read as a question**, at reduced confidence, with
//!    the derivation recorded. artm chooses the reading that stops.
//! 6. **A tool input that does not match its schema is malformed**, and goes to
//!    the retry rails for its one re-sample.
//! 7. **A description always exists.** Taken from the model's own sentence when
//!    there is one, derived from the command when there is not.

use std::time::Duration;

use serde_json::Value;

use artm_shell::TurnIntent;

use crate::conv::{ASK_TOOL, BASH_TOOL, FINISH_TOOL, ToolSet};
use crate::decision::{
    Decision, Derivation, Refusal, RefusalKind, StopReason, TurnDecision, confidence_for,
};
use crate::model::Model;
use crate::retry::WireFailure;
use crate::sse::MessagesResponse;
use crate::usage::TurnSpend;

/// What artm adds to a command the model could not have known to ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommandPolicy {
    /// Detach a command that has not finished by then.
    ///
    /// Set by artm, not by the model: `async_after` is an escape hatch for a
    /// command that unexpectedly ran long, and a model given the knob would
    /// reach for it as a way to run background work — which is what
    /// `cmd >log 2>&1 &` is for, and which bash already does properly.
    pub async_after: Option<Duration>,
}

/// Everything about the call that is not in the response body.
#[derive(Debug, Clone, Default)]
pub struct CallFacts {
    pub latency: Duration,
    pub request_id: Option<String>,
    /// The `max_tokens` that was sent. Carried so that a turn cut off at the
    /// ceiling can name the ceiling, which is the one number a human needs in
    /// order to decide whether to raise it.
    pub max_tokens: u32,
}

/// Turn a response into a decision, or hand the failure to the retry rails.
pub fn interpret(
    response: &MessagesResponse,
    tools: ToolSet,
    asked_for: Model,
    policy: CommandPolicy,
    facts: &CallFacts,
) -> std::result::Result<TurnDecision, WireFailure> {
    // The turn is recorded against the model that served it: a server-side
    // fallback re-runs the request elsewhere, and a model id this build has
    // never heard of is recorded as itself. An empty `model` field is the one
    // case with nothing to record, and there the asked-for model is the best
    // available fact.
    let served_by = response.model.parse::<Model>().unwrap_or_else(|_| {
        tracing::warn!(
            model = %response.model,
            "the response named no usable model; attributing the turn to the one asked for"
        );
        asked_for
    });
    let spend = TurnSpend::new(served_by, response.usage);

    let narration = narration(&response.content);
    let mut derivations = Vec::new();

    // Rails 1-3.
    let decision = match &response.stop_reason {
        StopReason::Refusal { category, explanation } => Decision::Refused(Refusal::permanent(
            RefusalKind::PolicyDecline { category: category.clone() },
            explanation.clone().unwrap_or_else(|| {
                "a safety classifier declined this request; rephrasing the task may help".into()
            }),
        )),
        StopReason::MaxTokens => {
            // Not a decision. The caller's retry rails refuse it, so that the
            // reason reaching the user names `max_tokens` rather than "the
            // model said something odd".
            return Err(WireFailure::Truncated { max_tokens: facts.max_tokens });
        }
        StopReason::PauseTurn => Decision::Refused(Refusal::transient(
            RefusalKind::NoDecision,
            "the turn paused for a server tool, and artm declares none",
        )),
        StopReason::Unknown(what) => Decision::Refused(Refusal::transient(
            RefusalKind::NoDecision,
            format!("the turn stopped for an unrecognised reason ({what})"),
        )),
        StopReason::EndTurn | StopReason::ToolUse | StopReason::StopSequence => {
            decide(&response.content, tools, policy, &narration, &mut derivations)?
        }
    };

    let tool_use_ids = tool_use_ids(&response.content);

    let description = describe(&decision, narration.as_deref(), &mut derivations);

    Ok(TurnDecision {
        confidence: confidence_for(&derivations),
        decision,
        derivations,
        stop: response.stop_reason.clone(),
        description,
        narration,
        reply: response.content.clone(),
        tool_use_ids,
        spend,
        latency: facts.latency,
        request_id: facts.request_id.clone(),
    })
}

/// Rails 4-6: what the content blocks say the model decided.
fn decide(
    content: &[Value],
    tools: ToolSet,
    policy: CommandPolicy,
    narration: &Option<String>,
    derivations: &mut Vec<Derivation>,
) -> std::result::Result<Decision, WireFailure> {
    let calls: Vec<&Value> = content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .collect();

    // Rail 4.
    if calls.len() > 1 {
        return Ok(Decision::Refused(Refusal::transient(
            RefusalKind::Ambiguous { calls: calls.len() },
            format!(
                "this turn contained {} tool calls. A turn is one decision: run a command, \
                 ask a question, or finish. Make one call.",
                calls.len()
            ),
        )));
    }

    // Rail 5.
    let Some(call) = calls.first() else {
        return Ok(match narration {
            Some(text) => {
                derivations.push(Derivation::TextOnlyTurnReadAsQuestion);
                Decision::Act(TurnIntent::Question { text: text.clone(), options: Vec::new() })
            }
            None => Decision::Refused(Refusal::transient(
                RefusalKind::NoDecision,
                "the turn contained neither a tool call nor any text",
            )),
        });
    };

    let name = call.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let input = call.get("input").cloned().unwrap_or(Value::Null);

    if !tools.is_decision_tool(&name) {
        return Ok(Decision::Refused(Refusal::transient(
            RefusalKind::MalformedToolUse {
                tool: name.clone(),
                detail: "not a tool offered on this turn".into(),
            },
            format!(
                "there is no tool called {name:?} on this run. The tools are bash, ask_user \
                 and finish."
            ),
        )));
    }

    // Rail 6.
    match name.as_str() {
        BASH_TOOL => bash(&input, policy),
        ASK_TOOL => {
            let question = required_string(&input, "question", ASK_TOOL)?;
            Ok(Decision::Act(TurnIntent::Question { text: question, options: ask_options(&input) }))
        }
        FINISH_TOOL => {
            let summary = match string_field(&input, "summary") {
                Some(s) => s,
                None => {
                    // `strict: true` should make this impossible, so it is a
                    // derivation rather than a refusal: the decision to stop is
                    // unambiguous, only the wording had to be sourced.
                    derivations.push(Derivation::SummaryTakenFromText);
                    narration.clone().unwrap_or_else(|| "finished, with no summary given".into())
                }
            };
            Ok(Decision::Act(TurnIntent::Done { summary }))
        }
        // Unreachable while `is_decision_tool` and this match agree, and a
        // refusal rather than a panic if they ever stop agreeing.
        other => Ok(Decision::Refused(Refusal::permanent(
            RefusalKind::MalformedToolUse {
                tool: other.to_string(),
                detail: "offered but not handled".into(),
            },
            format!(
                "artm offered the tool {other:?} and does not know what to do with a call to it"
            ),
        ))),
    }
}

/// The bash tool's two input shapes.
fn bash(input: &Value, policy: CommandPolicy) -> std::result::Result<Decision, WireFailure> {
    // `{"restart": true}` resets the shell session. artm-shell has no intent
    // for it: the shell is a leased, framed, human-shared resource, and
    // restarting it would throw away every variable and every `cd` the run has
    // accumulated. Refused with a reason the model can act on, rather than
    // silently ignored.
    if input.get("restart").and_then(Value::as_bool) == Some(true) {
        return Ok(Decision::Refused(Refusal::permanent(
            RefusalKind::UnsupportedToolInput { tool: BASH_TOOL.into(), detail: "restart".into() },
            "artm cannot restart the shell: it is shared with the human and holds this run's \
             accumulated state. If the shell is wedged, say so with ask_user.",
        )));
    }
    let command = required_string(input, "command", BASH_TOOL)?;
    if command.trim().is_empty() {
        return Err(WireFailure::MalformedToolUse {
            tool: BASH_TOOL.into(),
            detail: "the command is empty".into(),
        });
    }
    Ok(Decision::Act(TurnIntent::Command { command, async_after: policy.async_after }))
}

/// The most answers an `ask_user` call may offer; the rest are dropped.
///
/// Nine, because the card numbers them and one digit is what a list of
/// choices can be scanned at; a model offering more has written a menu, and
/// the person is better served typing. Enforced here because strict mode takes
/// no array constraints, so the schema cannot say it.
pub const ASK_OPTIONS_MAX: usize = 9;

/// The answers an `ask_user` call offered, cleaned: trimmed, blank and
/// repeated ones dropped, at most [`ASK_OPTIONS_MAX`].
///
/// Public so a transcript read back after a restart cleans the stored call
/// the same way the live turn did; two cleanings would drift.
///
/// **Lenient, unlike the question.** An options field that is missing, `null`
/// or the wrong shape is a question with nothing to choose from, which is a
/// question that still works: refusing the turn over a convenience would throw
/// away a decision the model made correctly.
#[must_use]
pub fn ask_options(input: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in input.get("options").and_then(Value::as_array).into_iter().flatten() {
        let Some(text) = item.as_str().map(str::trim) else { continue };
        if text.is_empty() || out.iter().any(|o| o == text) {
            continue;
        }
        out.push(text.to_owned());
        if out.len() == ASK_OPTIONS_MAX {
            break;
        }
    }
    out
}

fn string_field(input: &Value, field: &str) -> Option<String> {
    let s = input.get(field)?.as_str()?;
    (!s.trim().is_empty()).then(|| s.to_string())
}

fn required_string(
    input: &Value,
    field: &str,
    tool: &str,
) -> std::result::Result<String, WireFailure> {
    string_field(input, field).ok_or_else(|| WireFailure::MalformedToolUse {
        tool: tool.to_string(),
        detail: format!("no non-empty {field:?} field in {input}"),
    })
}

/// Every `tool_use.id`, in order. All of them: each one needs a `tool_result`
/// in the next message or the request after this is a 400.
fn tool_use_ids(content: &[Value]) -> Vec<String> {
    content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(ToString::to_string))
        .collect()
}

/// A turn the provider gave up on, as a decision the run can record.
///
/// Shared by every provider so that the one rule in it has one definition:
/// **`reply` is what was billed and can be replayed, or nothing.** A turn cut
/// off at `max_tokens` was paid for in full, and discarding it means the next
/// request pays for the same tokens again with no record of why. So when the
/// failure left content behind, it is kept if — and only if — every block in
/// it can go back to the API unchanged ([`replayable`]). A partial reply is
/// never kept, because dropping a block from a turn is an edit, and an edit to
/// a turn carrying signed thinking is a 400.
///
/// An empty reply is the honest value for a call that produced no content,
/// and the run records no assistant message for it: an assistant message with
/// no content is itself a 400.
pub(crate) fn refused_turn(
    refusal: Refusal,
    model: Model,
    latency: Duration,
    request_id: Option<String>,
    billed: Option<&[Value]>,
) -> TurnDecision {
    let description = refusal.kind.label();
    let reply = billed.filter(|c| replayable(c)).map(<[Value]>::to_vec).unwrap_or_default();
    let tool_use_ids = tool_use_ids(&reply);
    let narration = narration(&reply);
    TurnDecision {
        decision: Decision::Refused(refusal),
        confidence: confidence_for(&[]),
        derivations: Vec::new(),
        stop: if reply.is_empty() {
            StopReason::Unknown("no response".into())
        } else {
            StopReason::MaxTokens
        },
        description,
        narration,
        reply,
        tool_use_ids,
        // Already in the ledger: the provider recorded the usage when the
        // response arrived, before the rails saw the failure.
        spend: TurnSpend::new(model, crate::usage::Usage::default()),
        latency,
        request_id,
    }
}

/// Whether `content` can be sent back to the API exactly as it is.
///
/// Every block must be whole: a text block with text in it, a thinking block
/// with its signature (a block cut off mid-thought has none, and replaying it
/// is a 400), a `tool_use` with an id and an object input, or redacted
/// thinking with its data. A block type this build does not know is not
/// assumed to be whole.
#[must_use]
pub fn replayable(content: &[Value]) -> bool {
    let non_empty =
        |b: &Value, f: &str| b.get(f).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    !content.is_empty()
        && content.iter().all(|b| match b.get("type").and_then(Value::as_str) {
            Some("text") => non_empty(b, "text"),
            Some("thinking") => non_empty(b, "signature"),
            Some("redacted_thinking") => non_empty(b, "data"),
            Some("tool_use") => {
                non_empty(b, "id")
                    && non_empty(b, "name")
                    && b.get("input").is_some_and(Value::is_object)
            }
            _ => false,
        })
}

/// Every text block, joined. `None` when there is nothing but whitespace.
fn narration(content: &[Value]) -> Option<String> {
    let text: Vec<&str> = content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    let joined = text.join("\n").trim().to_string();
    (!joined.is_empty()).then_some(joined)
}

/// Rail 7: a description always exists.
fn describe(
    decision: &Decision,
    narration: Option<&str>,
    derivations: &mut Vec<Derivation>,
) -> String {
    /// One line, clipped at a width a roster can show.
    fn line(s: &str) -> String {
        let first = s.lines().next().unwrap_or("").trim();
        if first.chars().count() <= 72 {
            return first.to_string();
        }
        let mut out: String = first.chars().take(71).collect();
        out.push('…');
        out
    }

    if let Some(n) = narration {
        return line(n);
    }
    match decision {
        Decision::Act(TurnIntent::Command { command, .. }) => {
            derivations.push(Derivation::DescriptionDerived);
            line(command)
        }
        Decision::Act(TurnIntent::Question { text, .. }) => line(text),
        Decision::Act(TurnIntent::Done { summary }) => line(summary),
        Decision::Refused(r) => r.kind.label(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Usage;
    use artm_core::{Confidence, TaskState};
    use serde_json::json;

    fn response(content: Vec<Value>, stop: StopReason) -> MessagesResponse {
        MessagesResponse {
            id: "msg_1".into(),
            model: "claude-opus-5-5".into(),
            stop_reason: stop,
            content,
            usage: Usage { input_tokens: 10, output_tokens: 5, ..Usage::default() },
        }
    }

    fn facts() -> CallFacts {
        CallFacts { max_tokens: 32_000, ..CallFacts::default() }
    }

    fn run(r: &MessagesResponse) -> std::result::Result<TurnDecision, WireFailure> {
        interpret(r, ToolSet::full(), Model::Opus55, CommandPolicy::default(), &facts())
    }

    fn tool(name: &str, input: Value) -> Value {
        json!({ "type": "tool_use", "id": format!("toolu_{name}"), "name": name, "input": input })
    }

    fn text(s: &str) -> Value {
        json!({ "type": "text", "text": s })
    }

    #[test]
    fn a_bash_call_is_a_command_at_certain_confidence() {
        let r = response(
            vec![text("Running the tests."), tool(BASH_TOOL, json!({"command": "cargo test"}))],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("a bash call is a decision");
        assert_eq!(
            d.decision,
            Decision::Act(TurnIntent::Command { command: "cargo test".into(), async_after: None })
        );
        assert_eq!(d.task_state(), TaskState::Working);
        assert_eq!(d.confidence, Confidence::Certain);
        assert_eq!(d.description, "Running the tests.");
        assert_eq!(d.tool_use_id(), Some("toolu_bash"));
        assert_eq!(d.narration.as_deref(), Some("Running the tests."));
    }

    /// The whole point of the pivot, in one assertion.
    #[test]
    fn an_ask_user_call_is_awaiting_input_as_a_fact_not_a_guess() {
        let r = response(
            vec![tool(ASK_TOOL, json!({"question": "Rebase onto main, or merge?"}))],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("a question is a decision");
        assert_eq!(d.task_state(), TaskState::AwaitingInput);
        assert_eq!(d.confidence, Confidence::Certain);
        assert!(d.derivations.is_empty(), "nothing was derived");
        assert_eq!(d.description, "Rebase onto main, or merge?");
        assert!(!d.decision.needs_shell(), "a question never touches the shell");
    }

    fn asked_with(input: Value) -> Vec<String> {
        let r = response(vec![tool(ASK_TOOL, input)], StopReason::ToolUse);
        match run(&r).expect("a question is a decision").decision {
            Decision::Act(TurnIntent::Question { options, .. }) => options,
            other => panic!("not a question: {other:?}"),
        }
    }

    /// The answers a question offers come through in the model's order.
    #[test]
    fn a_question_carries_the_answers_it_offered() {
        let options = asked_with(json!({
            "question": "Rebase onto main, or merge?",
            "options": ["Rebase", "Merge"]
        }));
        assert_eq!(options, ["Rebase", "Merge"]);
    }

    /// `null`, absent or the wrong shape is a question with nothing to
    /// choose from, never a refused turn: the options are a convenience.
    #[test]
    fn missing_or_malformed_options_are_no_options_and_still_a_question() {
        assert!(asked_with(json!({"question": "q?", "options": null})).is_empty());
        assert!(asked_with(json!({"question": "q?"})).is_empty());
        assert!(asked_with(json!({"question": "q?", "options": "Rebase"})).is_empty());
        assert_eq!(asked_with(json!({"question": "q?", "options": [1, "Merge"]})), ["Merge"]);
    }

    /// Blank and repeated answers go, and no more than the card can number.
    #[test]
    fn options_are_trimmed_deduplicated_and_capped() {
        let many: Vec<String> = (1..=12).map(|n| format!("choice {n}")).collect();
        let options = asked_with(json!({"question": "q?", "options": many}));
        assert_eq!(options.len(), ASK_OPTIONS_MAX);
        assert_eq!(options[0], "choice 1");
        let options = asked_with(json!({"question": "q?", "options": ["  Yes ", "", "Yes", "No"]}));
        assert_eq!(options, ["Yes", "No"]);
    }

    /// Both vendors are offered the same field, required and nullable, which
    /// is what both strict modes accept.
    #[test]
    fn both_vendors_offer_options_as_a_required_nullable_list() {
        let anthropic = ToolSet::full().render();
        let ask = anthropic.iter().find(|t| t["name"] == ASK_TOOL).expect("ask_user");
        let openai = crate::openai::translate_tools(ToolSet::full());
        let ask_oai = openai.iter().find(|t| t["function"]["name"] == ASK_TOOL).expect("ask_user");
        for schema in [&ask["input_schema"], &ask_oai["function"]["parameters"]] {
            assert_eq!(schema["required"], json!(["question", "options"]), "{schema}");
            assert_eq!(schema["properties"]["options"]["anyOf"][1], json!({"type": "null"}));
        }
    }

    #[test]
    fn a_finish_call_is_finished_and_still_resumable() {
        let r = response(
            vec![tool(FINISH_TOOL, json!({"summary": "Tests pass; 3 files changed."}))],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("a finish is a decision");
        assert_eq!(d.task_state(), TaskState::Finished);
        assert!(!d.task_state().is_terminal());
        assert_eq!(d.confidence, Confidence::Certain);
    }

    /// Rail 1: a refusal arrives as a 200, so the content must not be trusted
    /// before the stop reason is read.
    #[test]
    fn a_policy_decline_is_read_from_the_stop_reason_before_any_content() {
        let r = response(
            // Content that would otherwise look like a perfectly good command.
            vec![tool(BASH_TOOL, json!({"command": "rm -rf /"}))],
            StopReason::Refusal {
                category: Some("cyber".into()),
                explanation: Some("declined".into()),
            },
        );
        let d = run(&r).expect("a decline is a decision, not an error");
        assert_eq!(d.task_state(), TaskState::Failed);
        let Decision::Refused(refusal) = &d.decision else { panic!("{:?}", d.decision) };
        assert_eq!(refusal.kind, RefusalKind::PolicyDecline { category: Some("cyber".into()) });
        assert!(!refusal.retryable);
        assert!(d.description.contains("cyber"), "{}", d.description);
    }

    /// Rail 3.
    #[test]
    fn a_turn_truncated_at_max_tokens_goes_to_the_retry_rails_not_to_a_decision() {
        let r =
            response(vec![tool(BASH_TOOL, json!({"command": "cargo tes"}))], StopReason::MaxTokens);
        let e = run(&r).expect_err("a truncated turn is not a decision");
        assert_eq!(
            e,
            WireFailure::Truncated { max_tokens: 32_000 },
            "the ceiling is named, because that is the number a human needs"
        );
    }

    /// Rail 4. "A command and also a question" is not a thing a turn can be.
    #[test]
    fn two_decisions_in_one_turn_are_refused_rather_than_resolved_by_picking_one() {
        let r = response(
            vec![
                tool(BASH_TOOL, json!({"command": "ls"})),
                tool(ASK_TOOL, json!({"question": "ok?"})),
            ],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("ambiguity is a decision about the turn");
        let Decision::Refused(refusal) = &d.decision else { panic!("{:?}", d.decision) };
        assert_eq!(refusal.kind, RefusalKind::Ambiguous { calls: 2 });
        assert!(refusal.retryable, "the model can be told and try again");
        assert!(refusal.reason.contains("one decision"), "{}", refusal.reason);
        assert_eq!(
            d.tool_use_ids,
            vec!["toolu_bash".to_string(), "toolu_ask_user".to_string()],
            "both calls still need a tool_result, or the next request is a 400"
        );
    }

    /// Rail 5, and the one place artm chooses a reading. It chooses the one
    /// that stops.
    #[test]
    fn a_text_only_turn_is_a_question_at_reduced_confidence_rather_than_a_guessed_finish() {
        let r = response(vec![text("I think the build is fine now?")], StopReason::EndTurn);
        let d = run(&r).expect("a text-only turn still decides something");
        assert_eq!(d.task_state(), TaskState::AwaitingInput);
        assert_eq!(d.confidence, Confidence::Medium);
        assert_eq!(d.derivations, vec![Derivation::TextOnlyTurnReadAsQuestion]);
        assert!(d.confidence_note().is_some_and(|n| n.contains("no tool call")));
        assert_ne!(d.task_state(), TaskState::Finished, "never guess success");
    }

    #[test]
    fn a_turn_with_neither_a_call_nor_text_is_no_decision_at_all() {
        let r = response(Vec::new(), StopReason::EndTurn);
        let d = run(&r).expect("an empty turn is reportable");
        let Decision::Refused(refusal) = &d.decision else { panic!("{:?}", d.decision) };
        assert_eq!(refusal.kind, RefusalKind::NoDecision);
        assert_eq!(d.task_state(), TaskState::Failed);
    }

    /// Rail 6.
    #[test]
    fn a_bash_call_with_no_command_field_is_malformed_and_names_the_tool() {
        let r = response(vec![tool(BASH_TOOL, json!({"cmd": "ls"}))], StopReason::ToolUse);
        let e = run(&r).expect_err("a missing command is not a command");
        let WireFailure::MalformedToolUse { tool, detail } = e else { panic!("{e:?}") };
        assert_eq!(tool, BASH_TOOL);
        assert!(detail.contains("command"), "{detail}");
    }

    #[test]
    fn an_empty_or_whitespace_command_is_malformed_rather_than_dispatched() {
        for bad in ["", "   ", "\n\t"] {
            let r = response(vec![tool(BASH_TOOL, json!({"command": bad}))], StopReason::ToolUse);
            assert!(run(&r).is_err(), "{bad:?} must not reach the shell");
        }
    }

    #[test]
    fn an_ask_user_call_with_no_question_is_malformed() {
        let r = response(vec![tool(ASK_TOOL, json!({}))], StopReason::ToolUse);
        assert!(run(&r).is_err());
    }

    /// A `finish` whose summary is missing is still unambiguously a finish, so
    /// it degrades rather than failing.
    #[test]
    fn a_finish_with_no_summary_degrades_rather_than_failing() {
        let r =
            response(vec![text("All green."), tool(FINISH_TOOL, json!({}))], StopReason::ToolUse);
        let d = run(&r).expect("a finish without a summary is still a finish");
        assert_eq!(d.decision, Decision::Act(TurnIntent::Done { summary: "All green.".into() }));
        assert_eq!(d.confidence, Confidence::Medium);
        assert_eq!(d.derivations, vec![Derivation::SummaryTakenFromText]);
    }

    #[test]
    fn a_bash_restart_is_refused_because_the_shell_holds_the_runs_state() {
        let r = response(vec![tool(BASH_TOOL, json!({"restart": true}))], StopReason::ToolUse);
        let d = run(&r).expect("a restart request is reportable, not an error");
        let Decision::Refused(refusal) = &d.decision else { panic!("{:?}", d.decision) };
        assert_eq!(
            refusal.kind,
            RefusalKind::UnsupportedToolInput { tool: BASH_TOOL.into(), detail: "restart".into() }
        );
        assert!(refusal.reason.contains("ask_user"), "it tells the model what to do instead");
    }

    #[test]
    fn a_hallucinated_tool_name_is_refused_and_the_real_tools_are_named() {
        let r = response(
            vec![tool("write_file", json!({"path": "a", "contents": "b"}))],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("an unknown tool is reportable");
        let Decision::Refused(refusal) = &d.decision else { panic!("{:?}", d.decision) };
        assert!(refusal.reason.contains("bash"), "{}", refusal.reason);
        assert!(refusal.reason.contains("ask_user"), "{}", refusal.reason);
    }

    #[test]
    fn a_run_without_bash_refuses_a_bash_call_rather_than_dispatching_it() {
        let r = response(vec![tool(BASH_TOOL, json!({"command": "ls"}))], StopReason::ToolUse);
        let d = interpret(
            &r,
            ToolSet::no_shell(),
            Model::Opus55,
            CommandPolicy::default(),
            &CallFacts::default(),
        )
        .expect("reportable");
        assert!(matches!(d.decision, Decision::Refused(_)));
    }

    /// Rail 7.
    #[test]
    fn a_command_with_no_narration_gets_a_description_derived_from_itself() {
        let r = response(
            vec![tool(BASH_TOOL, json!({"command": "cargo test -p artm-provider"}))],
            StopReason::ToolUse,
        );
        let d = run(&r).expect("decision");
        assert_eq!(d.description, "cargo test -p artm-provider");
        assert_eq!(d.derivations, vec![Derivation::DescriptionDerived]);
        assert_eq!(d.confidence, Confidence::Medium, "a derived description is not observed");
    }

    #[test]
    fn a_long_description_is_clipped_to_one_line_for_the_roster() {
        let long = "x".repeat(200);
        let r = response(vec![text(&format!("{long}\nsecond line"))], StopReason::EndTurn);
        let d = run(&r).expect("decision");
        assert_eq!(d.description.chars().count(), 72);
        assert!(d.description.ends_with('…'));
        assert!(!d.description.contains("second line"), "one line only");
    }

    /// A fallback's turn is recorded against the model that served it, not
    /// the one asked for.
    #[test]
    fn a_turn_served_by_a_fallback_model_is_recorded_against_that_model() {
        let mut r =
            response(vec![tool(FINISH_TOOL, json!({"summary": "done"}))], StopReason::ToolUse);
        r.model = "claude-haiku-5-5".into();
        r.usage = Usage { input_tokens: 1_000, output_tokens: 1_000, ..Usage::default() };
        let d = interpret(
            &r,
            ToolSet::full(),
            Model::Opus55,
            CommandPolicy::default(),
            &CallFacts::default(),
        )
        .expect("decision");
        assert_eq!(d.spend.model, Model::Haiku55);
        assert_eq!(d.spend.usage.output_tokens, 1_000);
    }

    /// A model this build does not know is recorded **as itself**, with its
    /// tokens counted. The turn is not lost and not attributed elsewhere.
    #[test]
    fn a_model_this_build_does_not_know_is_recorded_as_itself() {
        let mut r =
            response(vec![tool(FINISH_TOOL, json!({"summary": "done"}))], StopReason::ToolUse);
        r.model = "claude-opus-6".into();
        r.usage = Usage { input_tokens: 1_000, output_tokens: 1_000, ..Usage::default() };
        let d = run(&r).expect("an unknown model must not lose the turn");
        assert_eq!(d.spend.model.id(), "claude-opus-6", "recorded as what served it");
        assert_eq!(d.spend.usage.output_tokens, 1_000, "the tokens are still a fact");
    }

    /// The same, for a vendor artm has never heard of, which is the case the
    /// open model id exists for.
    #[test]
    fn a_turn_served_by_another_vendors_model_is_counted() {
        let mut r =
            response(vec![tool(FINISH_TOOL, json!({"summary": "done"}))], StopReason::ToolUse);
        r.model = "deepseek-reasoner".into();
        r.usage = Usage { input_tokens: 10, output_tokens: 20, ..Usage::default() };
        let d = run(&r).expect("decision");
        assert_eq!(d.spend.model.id(), "deepseek-reasoner");
        let mut ledger = crate::usage::Ledger::default();
        ledger.record(d.spend);
        assert_eq!(ledger.turns, 1);
        assert_eq!(ledger.usage.output_tokens, 20);
    }

    #[test]
    fn the_assistant_turn_is_carried_through_verbatim_for_replay() {
        let blocks = vec![
            json!({"type": "thinking", "thinking": "", "signature": "S", "future": 1}),
            tool(BASH_TOOL, json!({"command": "ls"})),
        ];
        let r = response(blocks.clone(), StopReason::ToolUse);
        let d = run(&r).expect("decision");
        assert_eq!(d.reply, blocks);
    }

    #[test]
    fn a_paused_or_unrecognised_stop_reason_is_reported_rather_than_read_as_a_finish() {
        for stop in [StopReason::PauseTurn, StopReason::Unknown("new_thing".into())] {
            let r = response(vec![text("hm")], stop.clone());
            let d = run(&r).expect("reportable");
            assert!(matches!(d.decision, Decision::Refused(_)), "{stop:?} -> {:?}", d.decision);
            assert_ne!(d.task_state(), TaskState::Finished);
        }
    }

    #[test]
    fn the_async_after_policy_is_artms_and_not_the_models() {
        let r =
            response(vec![tool(BASH_TOOL, json!({"command": "sleep 100"}))], StopReason::ToolUse);
        let d = interpret(
            &r,
            ToolSet::full(),
            Model::Opus55,
            CommandPolicy { async_after: Some(Duration::from_secs(300)) },
            &CallFacts::default(),
        )
        .expect("decision");
        assert_eq!(
            d.decision,
            Decision::Act(TurnIntent::Command {
                command: "sleep 100".into(),
                async_after: Some(Duration::from_secs(300)),
            })
        );
    }
}
