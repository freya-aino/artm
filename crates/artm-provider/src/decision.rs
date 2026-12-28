//! The structured turn decision, and the reason the pivot was worth it.
//!
//! artm used to read a pane of bytes and guess what the agent inside it was
//! doing. A line that ended in `? ` might be a question; it might be a compiler
//! diagnostic. `classify.rs` had twenty-four rules, a debounce window and a
//! flap guard, and the thing those twenty-four rules existed to approximate was
//! this: *which of four things did the model decide to do?*
//!
//! Now artm asks. The model's only way to end a turn is to call one of three
//! tools — `bash`, `ask_user`, `finish` — and which one it called is a field in
//! a JSON object, not a pattern on a screen. So:
//!
//! | The model called | [`Decision`] | [`artm_core::TaskState`] |
//! |---|---|---|
//! | `bash` | `Act(Command { .. })` | `Working` |
//! | `ask_user` | `Act(Question { .. })` | `AwaitingInput` |
//! | `finish` | `Act(Done { .. })` | `Finished` |
//! | nothing usable | `Refused(..)` | `Failed` |
//!
//! There is no regex in this crate. `AwaitingInput` — the state the whole
//! product exists to surface — is `Confidence::Certain` because the model put
//! it in a structured field, and the only paths that report anything lower are
//! the ones where artm genuinely had to derive something, each of which says so
//! in [`Derivation`].
//!
//! The decision *composes* with [`artm_shell::TurnIntent`] rather than
//! restating it. A second three-variant enum here would need a conversion in
//! artm-run, and a conversion is precisely where a fourth variant quietly stops
//! being handled. See ADR-0017.

use std::time::Duration;

use artm_core::{Confidence, TaskState};
use artm_shell::TurnIntent;

use crate::usage::TurnSpend;

/// What one model call decided.
///
/// Two variants, not four: the three *actionable* decisions are already an enum
/// in artm-shell, and the fourth case is not an intent at all — it is the
/// absence of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The model chose one of the three things a turn can be. Exactly one: the
    /// request disables parallel tool use, and a turn that nevertheless carries
    /// two actionable calls is a [`Refusal`], not a vote.
    Act(TurnIntent),
    /// No intent could be had. The model declined, said nothing actionable, or
    /// the service never produced a usable answer.
    Refused(Refusal),
}

impl Decision {
    /// The task state this decision asserts.
    ///
    /// A `const fn` match, which is the whole claim of the pivot: the state of
    /// a run is a projection of a structured field, computed the same way every
    /// time, with nothing to tune and nothing to debounce.
    ///
    /// `Finished` is deliberately not terminal — see
    /// [`TaskState::is_terminal`]. Answering a finished run puts it back to
    /// work, which is why `finish` is a decision and not an exit.
    #[must_use]
    pub const fn task_state(&self) -> TaskState {
        match self {
            Self::Act(TurnIntent::Command { .. }) => TaskState::Working,
            Self::Act(TurnIntent::Question { .. }) => TaskState::AwaitingInput,
            Self::Act(TurnIntent::Done { .. }) => TaskState::Finished,
            Self::Refused(_) => TaskState::Failed,
        }
    }

    /// Whether acting on this decision needs the run's shell.
    #[must_use]
    pub const fn needs_shell(&self) -> bool {
        match self {
            Self::Act(intent) => intent.needs_shell(),
            Self::Refused(_) => false,
        }
    }

    /// Whether another model call could plausibly produce a better answer.
    ///
    /// A question or a finish is not retryable in this sense — they are
    /// answers, and the next move belongs to the user.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Refused(r) => r.retryable,
            Self::Act(_) => false,
        }
    }
}

/// Why there is no intent.
///
/// Carries a `reason` written for two audiences at once: the human reading the
/// roster, and the model reading it back as a tool result on the next turn.
/// That dual purpose is why it is a sentence and not an error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub kind: RefusalKind,
    pub reason: String,
    /// Whether re-issuing the same request could plausibly succeed. The run
    /// loop decides what to do about it; this crate only says whether it would
    /// be pointless.
    pub retryable: bool,
}

impl Refusal {
    /// A refusal that another attempt might get past.
    #[must_use]
    pub fn transient(kind: RefusalKind, reason: impl std::fmt::Display) -> Self {
        Self { kind, reason: reason.to_string(), retryable: true }
    }

    /// A refusal that retrying cannot fix.
    #[must_use]
    pub fn permanent(kind: RefusalKind, reason: impl std::fmt::Display) -> Self {
        Self { kind, reason: reason.to_string(), retryable: false }
    }
}

/// The shapes a failed turn comes in.
///
/// Each one is a distinct thing that went wrong and a distinct thing to do
/// about it, which is why they are not one `Other(String)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalKind {
    /// `stop_reason: "refusal"` — a safety classifier declined. Arrives as an
    /// HTTP 200, so it is checked before any content is read.
    PolicyDecline {
        /// `stop_details.category`. An open set, so it stays a string.
        category: Option<String>,
    },
    /// `stop_reason: "max_tokens"`. The turn was cut off, possibly mid-tool
    /// call, so whatever command arrived cannot be trusted to be whole.
    ///
    /// Not retried automatically: the same request would spend the same budget
    /// to be truncated in the same place. Raising `max_tokens` is a decision,
    /// not a reflex.
    OutputTruncated { max_tokens: u32 },
    /// The turn ended with no tool call at all. The model said something, but
    /// not something artm can act on.
    NoDecision,
    /// More than one actionable tool call in one turn. "A command and also a
    /// question" is not a thing a turn can be, so artm refuses rather than
    /// picking.
    Ambiguous { calls: usize },
    /// A tool call whose input was not what the tool's schema promises —
    /// unparseable JSON, a missing field, or the wrong type.
    MalformedToolUse { tool: String, detail: String },
    /// A tool input artm understands but cannot yet act on. Distinct from
    /// `MalformedToolUse` because the model did nothing wrong.
    UnsupportedToolInput { tool: String, detail: String },
    /// The service never produced a usable response, after every retry that
    /// was correct to make.
    Transport { attempts: u32 },
    /// A 429 carrying `enforced_spend_limit_reached`: the organisation's spend
    /// limit. Distinct from [`Self::Transport`] because it is the one refusal
    /// that is true of every run at once and cannot clear until a human raises
    /// the limit, so it is the one that closes the floor.
    SpendCapReached,
}

impl RefusalKind {
    /// A short phrase for the roster.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::PolicyDecline { category: Some(c) } => format!("declined ({c})"),
            Self::PolicyDecline { category: None } => "declined".into(),
            Self::OutputTruncated { max_tokens } => format!("truncated at {max_tokens} tokens"),
            Self::NoDecision => "no decision".into(),
            Self::Ambiguous { calls } => format!("{calls} decisions in one turn"),
            Self::MalformedToolUse { tool, .. } => format!("malformed {tool} call"),
            Self::UnsupportedToolInput { tool, .. } => format!("unsupported {tool} input"),
            Self::Transport { attempts } => format!("unreachable after {attempts} attempt(s)"),
            Self::SpendCapReached => "spend limit reached".into(),
        }
    }
}

/// Something artm had to work out rather than read.
///
/// The existence of this type is the honesty mechanism. Every decision that is
/// not `Confidence::Certain` names what was derived, so a low-confidence state
/// in the roster can be explained without reading the provider's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Derivation {
    /// The turn ended with prose and no tool call, and artm read it as a
    /// question.
    ///
    /// It might equally have been a report of completion. artm chooses the
    /// reading that *stops*: waiting for a user who was not asked anything is
    /// recoverable, and claiming a run succeeded when it did not is not. The
    /// model is told, in the system prompt, that this is what will happen.
    TextOnlyTurnReadAsQuestion,
    /// The model called `finish` without a summary, so the summary was taken
    /// from the turn's text.
    SummaryTakenFromText,
    /// The one-line description for the roster was derived from the command
    /// rather than supplied.
    DescriptionDerived,
}

impl Derivation {
    /// What this derivation does to a decision's confidence.
    ///
    /// All three are `Medium`: derived rather than observed, which is exactly
    /// how `artm-core` defines that rung. Nothing in this crate produces `Low`
    /// — `Low` is for contradicting evidence, and a provider either got a
    /// structured field or it did not.
    #[must_use]
    pub const fn confidence(self) -> Confidence {
        Confidence::Medium
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TextOnlyTurnReadAsQuestion => {
                "the turn had no tool call, so its text was read as a question"
            }
            Self::SummaryTakenFromText => "finish carried no summary, so the turn's text was used",
            Self::DescriptionDerived => "no description was supplied, so the command was used",
        }
    }
}

/// Why the model stopped generating.
///
/// Kept as its own type rather than folded into the decision because it is the
/// field that must be inspected *before* the content: a refusal and a complete
/// answer are both HTTP 200, and a truncated turn can carry a tool call that
/// looks perfectly well-formed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    /// A safety classifier declined. `stop_details` is populated only here.
    Refusal {
        category: Option<String>,
        explanation: Option<String>,
    },
    /// A server tool needs the turn to continue. artm declares no server tools,
    /// so this should not arrive; it is represented so that it cannot be
    /// mistaken for `EndTurn`.
    PauseTurn,
    /// A stop reason this build does not know. Kept verbatim: a future value
    /// must be reportable, not silently read as "the model finished".
    Unknown(String),
}

impl StopReason {
    /// Parse the wire value.
    #[must_use]
    pub fn parse(s: &str) -> Self {
        match s {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "refusal" => Self::Refusal { category: None, explanation: None },
            "pause_turn" => Self::PauseTurn,
            other => Self::Unknown(other.to_string()),
        }
    }

    /// Whether this stop reason means the content can be acted on at all.
    #[must_use]
    pub const fn content_is_trustworthy(&self) -> bool {
        matches!(self, Self::EndTurn | Self::ToolUse | Self::StopSequence)
    }
}

/// One model call's complete result.
///
/// This is what the run loop receives, and it carries four things rather than
/// one because all four are needed to take the next step:
///
/// - the [`Decision`], which says what to do;
/// - the [`Confidence`] and any [`Derivation`], which say how much to trust it;
/// - the assistant turn's raw content blocks, which must be appended to the
///   conversation **unchanged** — thinking blocks are signed and bound to the
///   conversation that produced them, so editing history invalidates them and
///   the next request is a 400;
/// - the [`TurnSpend`], because the user is paying for this.
#[derive(Debug, Clone)]
pub struct TurnDecision {
    pub decision: Decision,
    /// `Certain` when the model stated the decision in a structured field.
    pub confidence: Confidence,
    /// What had to be derived, if anything. Empty when `confidence` is
    /// `Certain`.
    pub derivations: Vec<Derivation>,
    pub stop: StopReason,
    /// One line for the roster — what you read when you glance left to see what
    /// six agents are doing. Required even for a question, which is why it is
    /// not an `Option`: a run with no description is a run you have to open to
    /// understand.
    pub description: String,
    /// Prose the model emitted alongside its tool call, if any. For display,
    /// never for parsing.
    pub narration: Option<String>,
    /// The assistant message's content blocks, verbatim, for append-only
    /// replay. Opaque on purpose: artm does not know what every block type
    /// means and must not drop the ones it does not.
    pub reply: Vec<serde_json::Value>,
    /// Every `tool_use.id` in [`Self::reply`], in order.
    ///
    /// All of them, not just the one that produced the decision, and this is
    /// load-bearing: the replayed assistant turn is appended verbatim, and a
    /// `tool_use` block with no matching `tool_result` in the next user message
    /// is a 400. So a refused turn still has results to supply — the refusal's
    /// reason, with `is_error` set — and a turn refused *for* having two calls
    /// has two of them.
    pub tool_use_ids: Vec<String>,
    pub spend: TurnSpend,
    /// Wall time for the call, for the stall detector and for the roster.
    pub latency: Duration,
    /// The `request-id` header, which is what an Anthropic support question
    /// needs and what a `tracing` span should carry.
    pub request_id: Option<String>,
}

impl TurnDecision {
    /// The task state this turn puts the run into.
    #[must_use]
    pub const fn task_state(&self) -> TaskState {
        self.decision.task_state()
    }

    /// The id of the call that produced the decision, for the common case of
    /// exactly one.
    #[must_use]
    pub fn tool_use_id(&self) -> Option<&str> {
        self.tool_use_ids.first().map(String::as_str)
    }

    /// The turn as artm-shell wants it, for a decision that needs the shell.
    ///
    /// `None` for a question, a finish or a refusal — not because the data is
    /// missing but because none of those touch the shell, which is what makes a
    /// question cheap. The run loop that receives `None` has nothing to
    /// dispatch and should be reading [`Self::task_state`] instead.
    #[must_use]
    pub fn into_request(&self, budget: artm_shell::Budget) -> Option<artm_shell::TurnRequest> {
        match &self.decision {
            Decision::Act(intent @ TurnIntent::Command { .. }) => Some(artm_shell::TurnRequest {
                intent: intent.clone(),
                description: self.description.clone(),
                budget,
            }),
            _ => None,
        }
    }

    /// A one-line explanation of the confidence, for a tooltip or a log.
    ///
    /// Returns `None` when there is nothing to explain, which is the common
    /// case and the point.
    #[must_use]
    pub fn confidence_note(&self) -> Option<String> {
        if self.derivations.is_empty() {
            return None;
        }
        Some(self.derivations.iter().map(|d| d.as_str().to_string()).collect::<Vec<_>>().join("; "))
    }
}

/// Fold a set of derivations into a confidence.
///
/// `Certain` if nothing was derived, otherwise the lowest confidence any
/// derivation implies. Separate from `TurnDecision` so the rule is one function
/// with one test rather than a line repeated at each construction site.
#[must_use]
pub fn confidence_for(derivations: &[Derivation]) -> Confidence {
    derivations.iter().map(|d| d.confidence()).min().unwrap_or(Confidence::Certain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    use crate::usage::Usage;

    fn spend() -> TurnSpend {
        TurnSpend::new(Model::Opus55, Usage::default())
    }

    fn decision(decision: Decision, derivations: Vec<Derivation>) -> TurnDecision {
        TurnDecision {
            confidence: confidence_for(&derivations),
            decision,
            derivations,
            stop: StopReason::ToolUse,
            description: "a turn".into(),
            narration: None,
            reply: Vec::new(),
            tool_use_ids: Vec::new(),
            spend: spend(),
            latency: Duration::ZERO,
            request_id: None,
        }
    }

    /// The claim of the whole crate, as one test.
    #[test]
    fn each_decision_projects_to_exactly_one_task_state() {
        let cmd =
            Decision::Act(TurnIntent::Command { command: "cargo test".into(), async_after: None });
        let q = Decision::Act(TurnIntent::Question {
            text: "which crate?".into(),
            options: Vec::new(),
        });
        let done = Decision::Act(TurnIntent::Done { summary: "green".into() });
        let no = Decision::Refused(Refusal::permanent(RefusalKind::NoDecision, "said nothing"));

        assert_eq!(cmd.task_state(), TaskState::Working);
        assert_eq!(q.task_state(), TaskState::AwaitingInput);
        assert_eq!(done.task_state(), TaskState::Finished);
        assert_eq!(no.task_state(), TaskState::Failed);
    }

    /// The state the product exists to surface must not arrive as a guess.
    #[test]
    fn a_question_from_a_structured_field_is_certain() {
        let d = decision(
            Decision::Act(TurnIntent::Question {
                text: "rebase or merge?".into(),
                options: Vec::new(),
            }),
            Vec::new(),
        );
        assert_eq!(d.task_state(), TaskState::AwaitingInput);
        assert_eq!(d.confidence, Confidence::Certain);
        assert_eq!(d.confidence_note(), None, "nothing to explain");
    }

    #[test]
    fn a_derived_decision_is_never_certain_and_names_what_was_derived() {
        let d = decision(
            Decision::Act(TurnIntent::Question {
                text: "shall I continue?".into(),
                options: Vec::new(),
            }),
            vec![Derivation::TextOnlyTurnReadAsQuestion],
        );
        assert_eq!(d.confidence, Confidence::Medium);
        let note = d.confidence_note().expect("a derived decision explains itself");
        assert!(note.contains("no tool call"), "{note}");
    }

    #[test]
    fn confidence_is_certain_only_when_nothing_was_derived() {
        assert_eq!(confidence_for(&[]), Confidence::Certain);
        assert_eq!(
            confidence_for(&[Derivation::DescriptionDerived, Derivation::SummaryTakenFromText]),
            Confidence::Medium
        );
    }

    /// `Finished` is excluded from `is_terminal` upstream, and this crate
    /// depends on that: a finished run is answerable.
    #[test]
    fn a_finished_decision_is_not_terminal_because_it_can_be_resumed() {
        let done = Decision::Act(TurnIntent::Done { summary: "done".into() });
        assert_eq!(done.task_state(), TaskState::Finished);
        assert!(!done.task_state().is_terminal());
    }

    #[test]
    fn only_a_command_needs_the_shell() {
        assert!(
            Decision::Act(TurnIntent::Command { command: "ls".into(), async_after: None })
                .needs_shell()
        );
        assert!(
            !Decision::Act(TurnIntent::Question { text: "?".into(), options: Vec::new() })
                .needs_shell()
        );
        assert!(!Decision::Act(TurnIntent::Done { summary: "".into() }).needs_shell());
        assert!(
            !Decision::Refused(Refusal::transient(RefusalKind::Transport { attempts: 3 }, "529"))
                .needs_shell()
        );
    }

    /// Only a command crosses into the shell; the other three decisions are
    /// answered without touching it.
    #[test]
    fn only_a_command_becomes_a_shell_turn_request() {
        let budget = artm_shell::Budget::default();
        let cmd = decision(
            Decision::Act(TurnIntent::Command { command: "cargo test".into(), async_after: None }),
            Vec::new(),
        );
        let req = cmd.into_request(budget).expect("a command is a shell turn");
        assert_eq!(req.description, "a turn");
        assert_eq!(
            req.intent,
            TurnIntent::Command { command: "cargo test".into(), async_after: None }
        );

        let q = decision(
            Decision::Act(TurnIntent::Question { text: "?".into(), options: Vec::new() }),
            Vec::new(),
        );
        assert!(q.into_request(budget).is_none());
        let done = decision(Decision::Act(TurnIntent::Done { summary: "x".into() }), Vec::new());
        assert!(done.into_request(budget).is_none());
    }

    #[test]
    fn a_transient_refusal_is_retryable_and_a_permanent_one_is_not() {
        let t = Decision::Refused(Refusal::transient(
            RefusalKind::Transport { attempts: 4 },
            "overloaded",
        ));
        let p = Decision::Refused(Refusal::permanent(
            RefusalKind::PolicyDecline { category: Some("cyber".into()) },
            "declined",
        ));
        assert!(t.is_retryable());
        assert!(!p.is_retryable());
        assert_eq!(t.task_state(), TaskState::Failed);
        assert_eq!(p.task_state(), TaskState::Failed);
    }

    #[test]
    fn an_unknown_stop_reason_is_kept_rather_than_read_as_a_finished_turn() {
        let s = StopReason::parse("something_new_2027");
        assert_eq!(s, StopReason::Unknown("something_new_2027".into()));
        assert!(!s.content_is_trustworthy());
        assert_ne!(s, StopReason::EndTurn);
    }

    #[test]
    fn a_truncated_or_refused_turns_content_is_not_trustworthy() {
        assert!(!StopReason::MaxTokens.content_is_trustworthy());
        assert!(
            !StopReason::Refusal { category: None, explanation: None }.content_is_trustworthy()
        );
        assert!(!StopReason::PauseTurn.content_is_trustworthy());
        assert!(StopReason::ToolUse.content_is_trustworthy());
        assert!(StopReason::EndTurn.content_is_trustworthy());
    }

    #[test]
    fn every_refusal_kind_has_a_label_that_says_something() {
        let kinds = [
            RefusalKind::PolicyDecline { category: Some("bio".into()) },
            RefusalKind::PolicyDecline { category: None },
            RefusalKind::OutputTruncated { max_tokens: 32_000 },
            RefusalKind::NoDecision,
            RefusalKind::Ambiguous { calls: 2 },
            RefusalKind::MalformedToolUse { tool: "bash".into(), detail: "x".into() },
            RefusalKind::UnsupportedToolInput { tool: "bash".into(), detail: "restart".into() },
            RefusalKind::Transport { attempts: 5 },
        ];
        for k in kinds {
            let l = k.label();
            assert!(!l.is_empty(), "{k:?}");
            assert!(l.len() > 3, "{k:?} -> {l:?}");
        }
    }
}
