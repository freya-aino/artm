//! Token accounting, from what the vendor reported.
//!
//! Nothing here is estimated. artm does not tokenize, does not guess at a
//! ratio of bytes to tokens, and does not keep a local tokenizer to disagree
//! with the server's: every number in a [`Ledger`] came out of a response's
//! `usage` object.
//!
//! **Tokens, and nothing else.** A vendor reports usage, and what a run used is
//! a fact the responses carried.
//!
//! One subtlety is worth stating because it is easy to get wrong and does not
//! announce itself: **`input_tokens` is the uncached remainder only.** The
//! prompt's real size is `input_tokens + cache_creation_input_tokens +
//! cache_read_input_tokens`. A run that has been going for hours and reports
//! 4K input tokens is not small; it is cached. [`Usage::prompt_tokens`] is the
//! sum.

use std::ops::AddAssign;

use serde::{Deserialize, Serialize};

use crate::model::Model;

/// One response's `usage` object.
///
/// Field names match the wire exactly so that a reader can check them against
/// the API reference without a translation step, and so `serde` needs no
/// renames to be wrong about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// The *uncached* part of the prompt. Not the prompt's size.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens written to cache this request.
    pub cache_creation_input_tokens: u64,
    /// Tokens served from cache this request.
    pub cache_read_input_tokens: u64,
}

impl Usage {
    /// The prompt's real size.
    #[must_use]
    pub const fn prompt_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
    }

    /// The fraction of the prompt that was served from cache, in percent.
    ///
    /// Returns `None` for a request with no prompt at all rather than dividing
    /// by zero or reporting a confident 0%.
    #[must_use]
    pub const fn cache_hit_percent(&self) -> Option<u64> {
        let total = self.prompt_tokens();
        if total == 0 {
            return None;
        }
        Some(self.cache_read_input_tokens * 100 / total)
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.cache_creation_input_tokens =
            self.cache_creation_input_tokens.saturating_add(rhs.cache_creation_input_tokens);
        self.cache_read_input_tokens =
            self.cache_read_input_tokens.saturating_add(rhs.cache_read_input_tokens);
    }
}

/// One turn's usage, and the model that served it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSpend {
    /// Which model served this turn. May differ from the one that was asked
    /// for: a server-side refusal fallback re-runs the request elsewhere.
    pub model: Model,
    pub usage: Usage,
}

impl TurnSpend {
    #[must_use]
    pub const fn new(model: Model, usage: Usage) -> Self {
        Self { model, usage }
    }
}

/// Cumulative usage for one run.
///
/// Per-run rather than per-process, because the thing a user wants to know is
/// what *this agent* has used, and because artm's whole point is six of them
/// at once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Turns that produced a usage report. A turn that failed in transport
    /// before any response is not counted here, because it has no usage to
    /// count — see [`Ledger::failed_turns`].
    pub turns: u32,
    /// Calls that never produced a usage object at all.
    pub failed_turns: u32,
    pub usage: Usage,
    /// The most recent turn, for a caller that wants the last prompt's size
    /// beside the total.
    pub last: Option<TurnSpend>,
}

impl Ledger {
    /// Add a turn's usage.
    pub fn record(&mut self, spend: TurnSpend) {
        self.turns = self.turns.saturating_add(1);
        self.usage += spend.usage;
        self.last = Some(spend);
    }

    /// Note a call that produced no usage at all, so the turn count and the
    /// call count can be told apart.
    pub fn record_failure(&mut self) {
        self.failed_turns = self.failed_turns.saturating_add(1);
    }

    /// Note a call that failed, with whatever it had been billed for first.
    ///
    /// A stream that dies after `message_start` has been charged for its
    /// prompt, and recording it as a call with no usage would under-count
    /// exactly the runs that keep failing — the ones a token ceiling exists
    /// for. So a failure with usage is recorded as a turn with that usage, and
    /// only one with none at all is a [`Self::record_failure`].
    pub fn record_failed_call(&mut self, model: Model, billed: Usage) {
        if billed == Usage::default() {
            self.record_failure();
        } else {
            self.record(TurnSpend::new(model, billed));
        }
    }

    /// One line for the status bar.
    #[must_use]
    pub fn summary(&self) -> String {
        let cache = self
            .usage
            .cache_hit_percent()
            .map_or_else(|| "no prompt".to_string(), |pct| format!("{pct}% cached"));
        format!(
            "{} turn(s), {} in / {} out, {cache}",
            self.turns,
            self.usage.prompt_tokens(),
            self.usage.output_tokens
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_size_is_the_sum_and_not_the_input_token_field() {
        let u = Usage {
            input_tokens: 4_000,
            output_tokens: 500,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 196_000,
        };
        assert_eq!(u.prompt_tokens(), 200_000, "a cached run is not a small run");
        assert_eq!(u.cache_hit_percent(), Some(98));
    }

    #[test]
    fn a_turn_with_no_prompt_reports_no_cache_ratio_rather_than_zero_percent() {
        assert_eq!(Usage::default().cache_hit_percent(), None);
    }

    /// Turns on different models add up, whichever models they were.
    #[test]
    fn a_run_that_changes_model_sums_each_turns_usage() {
        let u = Usage { input_tokens: 1_000, output_tokens: 1_000, ..Usage::default() };
        let mut l = Ledger::default();
        l.record(TurnSpend::new(Model::Haiku55, u));
        l.record(TurnSpend::new(Model::new("deepseek-reasoner").expect("a model"), u));
        assert_eq!(l.turns, 2);
        assert_eq!(l.usage.prompt_tokens(), 2_000);
        assert_eq!(l.usage.output_tokens, 2_000);
    }

    #[test]
    fn a_call_that_produced_no_usage_is_counted_apart_from_a_turn() {
        let mut l = Ledger::default();
        l.record_failure();
        l.record_failure();
        l.record(TurnSpend::new(Model::Opus55, Usage::default()));
        assert_eq!(l.turns, 1);
        assert_eq!(l.failed_turns, 2);
    }

    /// A stream that failed after `message_start` was billed for its prompt,
    /// and the ledger says so rather than recording a free failure.
    #[test]
    fn a_failed_call_with_billed_usage_is_counted_with_that_usage() {
        let mut l = Ledger::default();
        let billed = Usage { input_tokens: 12, cache_read_input_tokens: 4_000, ..Usage::default() };
        l.record_failed_call(Model::Opus55, billed);
        l.record_failed_call(Model::Opus55, Usage::default());
        assert_eq!(l.usage.prompt_tokens(), 4_012, "the prompt was paid for");
        assert_eq!(l.turns, 1);
        assert_eq!(l.failed_turns, 1, "only the call with nothing billed is a bare failure");
    }

    #[test]
    fn the_ledger_summary_names_the_turns_the_tokens_and_the_cache_ratio() {
        let mut l = Ledger::default();
        l.record(TurnSpend::new(
            Model::Opus55,
            Usage {
                input_tokens: 1_000,
                output_tokens: 100,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 9_000,
            },
        ));
        let s = l.summary();
        assert!(s.contains("1 turn"), "{s}");
        assert!(s.contains("10000 in"), "{s}");
        assert!(s.contains("90% cached"), "{s}");
        assert!(!s.contains('$'), "tokens only: {s}");
    }
}
