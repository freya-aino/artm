//! Token and cost accounting, from what the API reported.
//!
//! Nothing here is estimated. artm does not tokenize, does not guess at a
//! ratio of bytes to tokens for billing, and does not keep a local tokenizer to
//! disagree with the server's: every number in a [`Ledger`] came out of a
//! response's `usage` object. A harness that spends a user's money has one
//! honest option, which is to report what it was told it spent.
//!
//! Two subtleties are worth stating because both are easy to get wrong and
//! neither announces itself:
//!
//! - **`input_tokens` is the uncached remainder only.** The prompt's real size
//!   is `input_tokens + cache_creation_input_tokens + cache_read_input_tokens`.
//!   A run that has been going for hours and reports 4K input tokens is not
//!   cheap; it is cached. [`Usage::prompt_tokens`] is the sum, and it is also
//!   what picks a long-context pricing tier.
//! - **Cost is summed per turn, not computed at the end.** A run may change
//!   model mid-flight — a cheap model for the mechanical turns, an expensive
//!   one when it gets stuck — so a ledger that stored totals and multiplied
//!   once would bill the whole run at the last model's rates.

use std::fmt;
use std::ops::AddAssign;

use serde::{Deserialize, Serialize};

use crate::model::{Model, Price};

/// Money, in nanodollars.
///
/// A `u64` of nanodollars tops out around $18 billion, which is enough, and it
/// adds associatively — unlike a sum of `f64` dollars, where a thousand turns
/// of fractions-of-a-cent arithmetic produces a total that does not quite match
/// the invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cost(pub u64);

impl Cost {
    pub const ZERO: Self = Self(0);

    /// Nanodollars.
    #[must_use]
    pub const fn nanodollars(self) -> u64 {
        self.0
    }

    /// `tokens` at `rate` nanodollars each.
    ///
    /// Saturating rather than wrapping: a cost that is absurdly large is a bug
    /// worth seeing as an absurdly large number, not as a small one.
    #[must_use]
    pub const fn of(tokens: u64, rate: u64) -> Self {
        Self(tokens.saturating_mul(rate))
    }
}

impl AddAssign for Cost {
    fn add_assign(&mut self, rhs: Self) {
        self.0 = self.0.saturating_add(rhs.0);
    }
}

impl std::ops::Add for Cost {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl fmt::Display for Cost {
    /// Dollars, to four decimal places — a hundredth of a cent, which is the
    /// granularity at which a single cheap turn is still visible.
    ///
    /// Formatted by integer division rather than by dividing into a float, so
    /// what is printed is exactly what is stored.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hundred_micros = self.0 / 100_000;
        write!(f, "${}.{:04}", hundred_micros / 10_000, hundred_micros % 10_000)
    }
}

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
    /// Tokens written to cache this request, at the write premium.
    pub cache_creation_input_tokens: u64,
    /// Tokens served from cache this request, at the read rate.
    pub cache_read_input_tokens: u64,
}

impl Usage {
    /// The prompt's real size, and the figure a long-context tier is chosen on.
    #[must_use]
    pub const fn prompt_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
    }

    /// What this usage costs under `model`'s price list, or `None` when artm
    /// has no price list for it.
    ///
    /// The tier is chosen from the prompt's size, then every component is
    /// priced at that tier — which is how the published long-context pricing
    /// works: it reprices the whole request, not the tokens past the threshold.
    ///
    /// Cache writes are billed at the 5-minute premium. artm does not use the
    /// 1-hour TTL (see `SPEC.md`), so tabulating the figure would be recording
    /// a rate nothing can produce.
    ///
    /// **`None` is the honest answer and not a gap to fill in.** artm calls any
    /// OpenAI-compatible endpoint now, and nobody can maintain a price table
    /// for every vendor's catalogue — the table would be wrong within a month
    /// and wrong silently, which is worse than absent. A run against an
    /// unpriced model reports its *tokens*, which are a fact the response
    /// carried, and declines to turn them into money it would be guessing at.
    #[must_use]
    pub fn cost(&self, model: Model) -> Option<Cost> {
        let tier = model.pricing()?.tier_for(self.prompt_tokens());
        let Price { input, output, cache_read } = tier;
        let write = tier.cache_write_5m();
        Some(
            Cost::of(self.input_tokens, input)
                + Cost::of(self.output_tokens, output)
                + Cost::of(self.cache_read_input_tokens, cache_read)
                + Cost::of(self.cache_creation_input_tokens, write),
        )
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

/// One turn's spend, priced at the model that served it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSpend {
    /// Which model served this turn. May differ from the one that was asked
    /// for: a server-side refusal fallback re-runs the request elsewhere and
    /// bills at the fallback's rates.
    pub model: Model,
    pub usage: Usage,
    /// `None` when artm has no price list for [`Self::model`]. See
    /// [`Usage::cost`].
    pub cost: Option<Cost>,
}

impl TurnSpend {
    #[must_use]
    pub fn new(model: Model, usage: Usage) -> Self {
        Self { model, usage, cost: usage.cost(model) }
    }
}

/// Cumulative spend for one run.
///
/// Per-run rather than per-process, because the thing a user wants to know is
/// what *this agent* has cost them, and because artm's whole point is six of
/// them at once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Turns that produced a usage report. A turn that failed in transport
    /// before any response is not counted here, because it has no usage to
    /// count — see [`Ledger::failed_turns`].
    pub turns: u32,
    /// Calls that never produced a usage object at all.
    pub failed_turns: u32,
    pub usage: Usage,
    /// The money this run has spent **on turns artm could price**. Read it
    /// beside [`Self::unpriced_turns`], which says how much of the run it
    /// leaves out.
    pub cost: Cost,
    /// Turns served by a model artm has no price list for.
    ///
    /// Counted rather than folded into `cost`, because a zero added to a total
    /// is indistinguishable from a turn that was free — and a ledger that
    /// quietly under-reports a bill is the one failure this module exists to
    /// prevent.
    pub unpriced_turns: u32,
    /// The most recent turn, for a roster that wants to show the last turn's
    /// cost beside the total.
    pub last: Option<TurnSpend>,
}

impl Ledger {
    /// Add a turn's spend.
    pub fn record(&mut self, spend: TurnSpend) {
        self.turns = self.turns.saturating_add(1);
        self.usage += spend.usage;
        match spend.cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced_turns = self.unpriced_turns.saturating_add(1),
        }
        self.last = Some(spend);
    }

    /// What this run has spent, when artm could price all of it.
    ///
    /// `None` as soon as one turn was served by a model with no price list: a
    /// partial total presented as a total is the lie, not the absence.
    #[must_use]
    pub const fn total_cost(&self) -> Option<Cost> {
        if self.unpriced_turns > 0 { None } else { Some(self.cost) }
    }

    /// Note a call that produced no usage at all, so the turn count and the
    /// call count can be told apart.
    pub fn record_failure(&mut self) {
        self.failed_turns = self.failed_turns.saturating_add(1);
    }

    /// One line for the status bar.
    #[must_use]
    pub fn summary(&self) -> String {
        let cache = self
            .usage
            .cache_hit_percent()
            .map_or_else(|| "no prompt".to_string(), |pct| format!("{pct}% cached"));
        let money = match self.total_cost() {
            Some(cost) => cost.to_string(),
            None if self.unpriced_turns == self.turns => "cost unknown".to_owned(),
            // Some of it is priced and some is not, so say both rather than
            // presenting the priced part as the bill.
            None => format!("{} plus {} unpriced turn(s)", self.cost, self.unpriced_turns),
        };
        format!(
            "{money} over {} turn(s), {} in / {} out, {cache}",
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

    /// Worked by hand against the published rates so the arithmetic itself is
    /// pinned, not just its shape.
    #[test]
    fn a_turn_is_priced_from_the_reported_usage_alone() {
        let u = Usage {
            input_tokens: 10_000,
            output_tokens: 1_000,
            cache_creation_input_tokens: 20_000,
            cache_read_input_tokens: 100_000,
        };
        // 10_000 * 4000 = 40_000_000
        // 1_000 * 20_000 = 20_000_000
        // 100_000 * 200 = 20_000_000
        // 20_000 * 5000 = 100_000_000   (1.25x the 4000 input rate)
        assert_eq!(u.cost(Model::Opus55), Some(Cost(180_000_000)));
        assert_eq!(u.cost(Model::Opus55).expect("priced").to_string(), "$0.1800");
    }

    /// The reason the long-context tier is modelled at all: a prompt one token
    /// over the threshold reprices the entire request, not the overflow.
    #[test]
    fn crossing_haikus_long_context_threshold_reprices_the_whole_request() {
        let under = Usage { input_tokens: 100_000, output_tokens: 1_000, ..Usage::default() };
        let over = Usage { input_tokens: 100_001, output_tokens: 1_000, ..Usage::default() };
        // 100_000 * 100 + 1_000 * 500 = 10_500_000
        assert_eq!(under.cost(Model::Haiku55), Some(Cost(10_500_000)));
        // 100_001 * 500 + 1_000 * 2_500 = 52_500_500
        assert_eq!(over.cost(Model::Haiku55), Some(Cost(52_500_500)));
        assert!(
            over.cost(Model::Haiku55).expect("priced").nanodollars()
                > under.cost(Model::Haiku55).expect("priced").nanodollars() * 4,
            "one extra token must not be a rounding difference"
        );
    }

    /// The ledger sums per-turn costs, so a run that switched models is billed
    /// at the rates that actually applied.
    #[test]
    fn a_run_that_changes_model_is_billed_at_each_turns_own_rates() {
        let u = Usage { input_tokens: 1_000, output_tokens: 1_000, ..Usage::default() };
        let mut l = Ledger::default();
        l.record(TurnSpend::new(Model::Haiku55, u));
        l.record(TurnSpend::new(Model::Opus55, u));
        // haiku: 1_000*100 + 1_000*500 = 600_000
        // opus:  1_000*4_000 + 1_000*20_000 = 24_000_000
        assert_eq!(l.cost, Cost(24_600_000));
        assert_eq!(l.turns, 2);
        assert_eq!(l.usage.output_tokens, 2_000);
        // Priced once at the last model's rates it would have been 48_000_000.
        assert_ne!(Some(l.cost), l.usage.cost(Model::Opus55));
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

    #[test]
    fn cost_is_formatted_by_integer_division_so_it_matches_what_is_stored() {
        assert_eq!(Cost::ZERO.to_string(), "$0.0000");
        assert_eq!(Cost(100_000).to_string(), "$0.0001");
        assert_eq!(Cost(1_000_000_000).to_string(), "$1.0000");
        assert_eq!(Cost(12_345_600_000).to_string(), "$12.3456");
    }

    #[test]
    fn summing_costs_saturates_rather_than_wrapping_to_a_small_number() {
        let mut c = Cost(u64::MAX);
        c += Cost(u64::MAX);
        assert_eq!(c, Cost(u64::MAX));
    }

    #[test]
    fn the_ledger_summary_names_the_cost_the_turns_and_the_cache_ratio() {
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
        assert!(s.starts_with('$'), "{s}");
    }
}
