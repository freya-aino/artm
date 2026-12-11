//! Which models artm calls, and what each one costs and refuses.
//!
//! Every fact in this module was taken from Anthropic's published reference on
//! 2026-12-11 and is pinned here rather than inferred: a model id, a price, a
//! context window, and — most importantly — the *400s*. The current generation
//! rejects several parameters that an older integration would send as a matter
//! of course (`temperature`, `budget_tokens`, a forced `tool_choice`), and a
//! request that sends one fails outright rather than degrading. Encoding those
//! as per-model predicates means the request builder cannot assemble a body the
//! model will reject, and a test can state the rule as a sentence.
//!
//! The prices are integers. A rate of `$4.00 / MTok` is exactly 4000
//! nanodollars per token, every rate in the table divides evenly at that scale,
//! and cumulative cost over a long run therefore adds up without a float's
//! drift. See [`crate::cost`].

use std::fmt;

use artm_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// How hard the model is told to think.
///
/// The one knob that trades quality against spend within a single model, and
/// the replacement for the retired `budget_tokens`. Sending a thinking budget
/// to any model in [`Model`] is a 400.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl Effort {
    /// The wire spelling. `XHigh` is `xhigh`, with no separator.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Effort {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            "max" => Self::Max,
            other => {
                return Err(Error::Config(format!(
                    "unknown effort {other:?}: expected low, medium, high, xhigh or max"
                )));
            }
        })
    }
}

/// A price list, in nanodollars per token.
///
/// Nanodollars because every published rate is a whole number of them: `$0.10 /
/// MTok` is 100, `$4.00 / MTok` is 4000, and a cache read at `$0.20 / MTok` is
/// 200. Integer arithmetic over a thousand turns is exact; `f64` dollars are
/// not, and a cost ledger that disagrees with the invoice is worse than no
/// ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub input: u64,
    pub output: u64,
    /// Serving a prompt from cache. Published per model rather than derived,
    /// because the ratio is not uniform: 0.05x on Opus 5.5 and Sonnet 5.5,
    /// 0.025x on Fable 5.2, and the generic ~0.1x elsewhere.
    pub cache_read: u64,
}

impl Price {
    /// Writing a 5-minute cache entry: 1.25x the input rate.
    ///
    /// Computed rather than tabulated so the premium cannot drift away from the
    /// base rate it is a multiple of. Every rate in the table is divisible by
    /// four at nanodollar scale, so this is exact.
    #[must_use]
    pub const fn cache_write_5m(&self) -> u64 {
        self.input * 5 / 4
    }

    /// Writing a 1-hour cache entry: 2x the input rate.
    #[must_use]
    pub const fn cache_write_1h(&self) -> u64 {
        self.input * 2
    }
}

/// A model's full price list, including any long-context tier.
///
/// Haiku 5.5 is cheap until the prompt crosses 100K tokens and then costs five
/// times as much, which for a harness whose context grows every turn is not a
/// footnote: it is the difference between the cheap model and the mid model.
/// Representing it means the ledger stops being wrong halfway through a long
/// run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pricing {
    pub base: Price,
    /// `(threshold, price)`: once the *prompt* exceeds `threshold` tokens, the
    /// whole request is billed at `price`.
    pub long_context: Option<(u64, Price)>,
}

impl Pricing {
    /// The rates that apply to a request whose prompt was `prompt_tokens` long.
    #[must_use]
    pub const fn tier_for(&self, prompt_tokens: u64) -> Price {
        match self.long_context {
            Some((threshold, price)) if prompt_tokens > threshold => price,
            _ => self.base,
        }
    }
}

/// The models artm calls.
///
/// Four, deliberately: the current Opus, Sonnet and Haiku, plus Fable for the
/// work the Opus tier cannot finish. Each is the current id in its line, and
/// the ids are complete as written — appending a date suffix to any of them is
/// a 404, and this enum exists partly so nobody is tempted to build one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Model {
    /// `claude-opus-5-5`. The default, and the right answer unless measurement
    /// says otherwise.
    #[default]
    Opus55,
    /// `claude-sonnet-5-5`.
    Sonnet55,
    /// `claude-haiku-5-5`. Cheap below a 100K prompt; see [`Pricing`].
    Haiku55,
    /// `claude-fable-5-2`. The most capable tier, at twice Opus 5.5's price.
    Fable52,
}

impl Model {
    /// Every model, for exhaustive tests and for `--help` text.
    pub const ALL: [Self; 4] = [Self::Opus55, Self::Sonnet55, Self::Haiku55, Self::Fable52];

    /// The exact wire id. Never append a date to it.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Opus55 => "claude-opus-5-5",
            Self::Sonnet55 => "claude-sonnet-5-5",
            Self::Haiku55 => "claude-haiku-5-5",
            Self::Fable52 => "claude-fable-5-2",
        }
    }

    /// Published rates, verified 2026-12-11.
    #[must_use]
    pub const fn pricing(self) -> Pricing {
        match self {
            // $4 / $20 per MTok, cache reads $0.20.
            Self::Opus55 => Pricing {
                base: Price { input: 4_000, output: 20_000, cache_read: 200 },
                long_context: None,
            },
            // $2 / $10 per MTok, cache reads $0.10.
            Self::Sonnet55 => Pricing {
                base: Price { input: 2_000, output: 10_000, cache_read: 100 },
                long_context: None,
            },
            // $0.10 / $0.50 per MTok up to a 100K prompt, $0.50 / $2.50 above.
            //
            // The cache-read rate is the one figure here that is NOT published
            // per model; the generic rule is ~0.1x base input, which is $0.01 /
            // MTok = 10 nanodollars. Recorded as a derivation, not as a fact.
            Self::Haiku55 => Pricing {
                base: Price { input: 100, output: 500, cache_read: 10 },
                long_context: Some((
                    100_000,
                    Price { input: 500, output: 2_500, cache_read: 50 },
                )),
            },
            // $8 / $40 per MTok, cache reads $0.20 (0.025x -- the cheapest
            // read-to-miss ratio of the four, which is why a keep-alive beats
            // the 1-hour TTL on this model).
            Self::Fable52 => Pricing {
                base: Price { input: 8_000, output: 40_000, cache_read: 200 },
                long_context: None,
            },
        }
    }

    /// Context window, in tokens. All four are 1M.
    #[must_use]
    pub const fn context_window(self) -> u32 {
        1_000_000
    }

    /// Ceiling on `max_tokens`. All four are 128K.
    ///
    /// Note that thinking tokens count against it, so a turn cap chosen for the
    /// visible answer alone will truncate mid-thought.
    #[must_use]
    pub const fn max_output_tokens(self) -> u32 {
        128_000
    }

    /// Shortest prefix that will produce a cache entry.
    ///
    /// Below it a `cache_control` marker is silently ignored — no error, just
    /// `cache_creation_input_tokens: 0` — which is why
    /// [`crate::conv::SystemPrompt`] declines to mark a prefix it believes is
    /// too short rather than marking it and hoping.
    #[must_use]
    pub const fn cache_minimum_tokens(self) -> u32 {
        512
    }

    /// The effort this model runs at when `output_config.effort` is omitted.
    ///
    /// Not uniform, which is the reason artm always sends it explicitly: the
    /// same request would think harder on Sonnet 5.5 than on Opus 5.5 purely by
    /// omission. Pinning a model's own default costs nothing — it renders the
    /// same and so caches the same.
    #[must_use]
    pub const fn default_effort(self) -> Effort {
        match self {
            Self::Opus55 | Self::Haiku55 => Effort::Medium,
            Self::Sonnet55 | Self::Fable52 => Effort::High,
        }
    }

    /// Whether `thinking: {"type": "disabled"}` is accepted.
    ///
    /// False for all four, at every effort artm uses. Opus 5.5 and Sonnet 5.5
    /// reject it outright, Fable 5.2 thinks unconditionally, and Haiku 5.5
    /// accepts it only at `high` or below — which is a conditional artm has no
    /// use for. artm omits the parameter, which means adaptive.
    #[must_use]
    pub const fn accepts_disabled_thinking(self) -> bool {
        false
    }

    /// Whether `tool_choice` may be `any` or `{type: "tool"}`.
    ///
    /// False for all four: forced tool use is a 400 on this generation, on
    /// `count_tokens` and Batches too. artm therefore sends `auto` and gets
    /// schema-valid arguments from `strict: true` instead — see
    /// [`crate::conv::ToolSet`].
    #[must_use]
    pub const fn accepts_forced_tool_choice(self) -> bool {
        false
    }

    /// Whether the server-side refusal fallback parameter is accepted.
    ///
    /// Haiku 5.5 has no server-side fallback and returns a 400 for a
    /// `fallbacks` list, so the request builder omits both the parameter and
    /// its beta header there. The other three take it, and artm sends the
    /// `"default"` form so there is no fallback model list to maintain.
    #[must_use]
    pub const fn accepts_server_side_fallback(self) -> bool {
        !matches!(self, Self::Haiku55)
    }

    /// Whether this model's safety classifiers can return
    /// `stop_reason: "refusal"`.
    ///
    /// True for all four. It arrives as an HTTP 200, which is why
    /// [`crate::decision`] checks the stop reason before it looks at any
    /// content.
    #[must_use]
    pub const fn can_refuse(self) -> bool {
        true
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl std::str::FromStr for Model {
    type Err = Error;

    /// Accepts the exact wire id, or a bare tier name for the current model in
    /// that line.
    ///
    /// Deliberately strict about everything else. A near-miss id like
    /// `claude-opus-5.5` is a 404 at the API with a message that reveals
    /// nothing, so catching it here — with the alternatives named — is the
    /// difference between a config error and a baffling runtime failure.
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "claude-opus-5-5" | "opus" => Self::Opus55,
            "claude-sonnet-5-5" | "sonnet" => Self::Sonnet55,
            "claude-haiku-5-5" | "haiku" => Self::Haiku55,
            "claude-fable-5-2" | "fable" => Self::Fable52,
            other => {
                return Err(Error::Config(format!(
                    "unknown model {other:?}: expected one of {}, or opus/sonnet/haiku/fable",
                    Self::ALL.map(Self::id).join(", ")
                )));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_id_is_exactly_the_published_string() {
        assert_eq!(Model::Opus55.id(), "claude-opus-5-5");
        assert_eq!(Model::Sonnet55.id(), "claude-sonnet-5-5");
        assert_eq!(Model::Haiku55.id(), "claude-haiku-5-5");
        assert_eq!(Model::Fable52.id(), "claude-fable-5-2");
    }

    /// A date-suffixed id is the classic stale-training-data mistake and the
    /// API answers it with a 404 that does not say the id was malformed.
    #[test]
    fn no_model_id_carries_a_date_suffix() {
        for m in Model::ALL {
            let id = m.id();
            assert!(
                !id.chars().rev().take(8).all(|c| c.is_ascii_digit()),
                "{id} looks date-suffixed"
            );
        }
    }

    #[test]
    fn a_near_miss_model_id_is_a_config_error_naming_the_alternatives() {
        let e = "claude-opus-5.5".parse::<Model>().expect_err("dotted id must be refused");
        let msg = e.to_string();
        assert!(msg.contains("claude-opus-5-5"), "{msg}");
        assert!(msg.contains("claude-fable-5-2"), "{msg}");
    }

    #[test]
    fn tier_names_resolve_to_the_current_model_in_that_line() {
        assert_eq!("opus".parse::<Model>().unwrap(), Model::Opus55);
        assert_eq!("sonnet".parse::<Model>().unwrap(), Model::Sonnet55);
        assert_eq!("haiku".parse::<Model>().unwrap(), Model::Haiku55);
        assert_eq!("fable".parse::<Model>().unwrap(), Model::Fable52);
    }

    #[test]
    fn the_default_model_is_the_current_opus() {
        assert_eq!(Model::default(), Model::Opus55);
    }

    /// Every rate divides evenly at nanodollar scale, which is the premise the
    /// integer ledger rests on.
    #[test]
    fn the_cache_write_premium_is_exact_at_nanodollar_scale() {
        for m in Model::ALL {
            let p = m.pricing();
            for price in [Some(p.base), p.long_context.map(|(_, q)| q)].into_iter().flatten() {
                assert_eq!(price.input % 4, 0, "{m}: input rate must divide by 4");
                assert_eq!(price.cache_write_5m(), price.input + price.input / 4);
                assert_eq!(price.cache_write_1h(), price.input * 2);
            }
        }
    }

    #[test]
    fn haiku_crosses_into_a_long_context_tier_and_the_others_do_not() {
        let haiku = Model::Haiku55.pricing();
        assert_eq!(haiku.tier_for(100_000).input, 100, "at the threshold, still cheap");
        assert_eq!(haiku.tier_for(100_001).input, 500, "one token over costs 5x");
        for m in [Model::Opus55, Model::Sonnet55, Model::Fable52] {
            let p = m.pricing();
            assert!(p.long_context.is_none(), "{m} has no long-context tier");
            assert_eq!(p.tier_for(999_999), p.base);
        }
    }

    #[test]
    fn each_model_pins_its_documented_default_effort() {
        assert_eq!(Model::Opus55.default_effort(), Effort::Medium);
        assert_eq!(Model::Haiku55.default_effort(), Effort::Medium);
        assert_eq!(Model::Sonnet55.default_effort(), Effort::High);
        assert_eq!(Model::Fable52.default_effort(), Effort::High);
    }

    #[test]
    fn no_current_model_accepts_a_forced_tool_choice_or_disabled_thinking() {
        for m in Model::ALL {
            assert!(!m.accepts_forced_tool_choice(), "{m}");
            assert!(!m.accepts_disabled_thinking(), "{m}");
            assert!(m.can_refuse(), "{m}");
        }
    }

    #[test]
    fn haiku_alone_has_no_server_side_refusal_fallback() {
        assert!(!Model::Haiku55.accepts_server_side_fallback());
        for m in [Model::Opus55, Model::Sonnet55, Model::Fable52] {
            assert!(m.accepts_server_side_fallback(), "{m}");
        }
    }

    #[test]
    fn effort_names_roundtrip_and_xhigh_has_no_separator() {
        for e in [Effort::Low, Effort::Medium, Effort::High, Effort::XHigh, Effort::Max] {
            assert_eq!(e.as_str().parse::<Effort>().unwrap(), e);
            assert_eq!(serde_json::to_string(&e).unwrap(), format!("\"{}\"", e.as_str()));
        }
        assert_eq!(Effort::XHigh.as_str(), "xhigh");
    }

    #[test]
    fn an_unknown_effort_is_a_config_error_naming_the_alternatives() {
        let e = "extreme".parse::<Effort>().expect_err("must be refused");
        assert!(e.to_string().contains("xhigh"), "{e}");
    }
}
