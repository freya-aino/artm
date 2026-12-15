//! Which model artm calls, and what it costs and refuses.
//!
//! ## Why this is not an enum any more
//!
//! It was four variants — the current Opus, Sonnet, Haiku and Fable — and that
//! was right while artm spoke to exactly one vendor. It stopped being right the
//! moment [`crate::openai`] existed, because the [`Provider`](crate::Provider)
//! trait returns a `Model` and there is no variant that can hold
//! `deepseek-reasoner` or a model id somebody's local server made up this
//! morning. A closed set of model ids is a closed set of vendors.
//!
//! So a `Model` is now an **open identifier**: any non-empty id that fits in 64
//! bytes, still `Copy`, still comparable, with the four Anthropic ids as
//! associated constants so that `Model::Opus55` means what it always meant.
//!
//! The thing an open set loses is the thing this module was for, and it is
//! deliberately **not** lost: a near-miss id like `claude-opus-5.5` is a 404
//! whose message tells you nothing, and catching it at load is the difference
//! between a config error and a baffling runtime failure. That check now lives
//! in [`Model::anthropic_checked`], which is what the Anthropic backend and the
//! configuration use. It fires on an unknown `claude-*` id and is silent about
//! everything else, because `gpt-5-codex` is not artm's business to validate —
//! only the vendor knows its own catalogue.
//!
//! ## What is known about a model, and what is merely true of Anthropic's
//!
//! Every fact below was taken from Anthropic's published reference on
//! 2026-12-11 and applies to the four ids in [`Model::ALL`]. For any other id
//! artm knows **nothing**, and each accessor says so in the way that cannot
//! cause a bad request:
//!
//! - [`Model::pricing`] returns `None`. A ledger reports tokens and declines to
//!   invent a dollar figure, which is the only honest option — see
//!   [`crate::cost`].
//! - The `accepts_*` predicates return `false`, so the request builder omits
//!   every optional parameter rather than sending one a foreign endpoint will
//!   reject with a 400.
//! - The limits fall back to conservative figures that no real endpoint is
//!   smaller than.
//!
//! The prices are integers. A rate of `$4.00 / MTok` is exactly 4000
//! nanodollars per token, every rate in the table divides evenly at that scale,
//! and cumulative cost over a long run therefore adds up without a float's
//! drift.

use std::fmt;

use artm_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// How hard the model is told to think.
///
/// The one knob that trades quality against spend within a single model, and
/// the replacement for the retired `budget_tokens`. Sending a thinking budget
/// to any model in [`Model::ALL`] is a 400.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Price {
    pub input: u64,
    pub output: u64,
    /// Serving a prompt from cache. Published per model rather than derived,
    /// because the ratio is not uniform.
    pub cache_read: u64,
}

impl Price {
    /// Writing a 5-minute cache entry: 1.25x the input rate.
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

/// The longest model id artm will hold.
///
/// Sixty-four bytes is comfortably more than any published id — the longest in
/// common use is around thirty — and keeping it fixed is what lets `Model` stay
/// `Copy`, which in turn is what let this type stop being an enum without
/// touching the hundred places that pass one around by value.
const ID_CAP: usize = 64;

/// A model artm can call, named by its exact wire id.
///
/// `Copy`, so it behaves exactly as the enum it replaced. Equality and hashing
/// compare the id's bytes and nothing else, so two `Model`s are equal when
/// their ids are.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Model {
    bytes: [u8; ID_CAP],
    len: u8,
}

// The four that were variants. Named exactly as they were so that every
// `Model::Opus55` in the workspace keeps compiling and keeps meaning the same
// thing.
#[allow(
    non_upper_case_globals,
    reason = "these were enum variants and the names are kept so the change is source-compatible"
)]
impl Model {
    /// `claude-opus-5-5`. The default, and the right answer unless measurement
    /// says otherwise.
    pub const Opus55: Self = Self::literal("claude-opus-5-5");
    /// `claude-sonnet-5-5`.
    pub const Sonnet55: Self = Self::literal("claude-sonnet-5-5");
    /// `claude-haiku-5-5`. Cheap below a 100K prompt; see [`Pricing`].
    pub const Haiku55: Self = Self::literal("claude-haiku-5-5");
    /// `claude-fable-5-2`. The most capable tier, at twice Opus 5.5's price.
    pub const Fable52: Self = Self::literal("claude-fable-5-2");
}

impl Model {
    /// Every model artm knows the facts about. Not every model it can call.
    pub const ALL: [Self; 4] = [Self::Opus55, Self::Sonnet55, Self::Haiku55, Self::Fable52];

    /// A model from a literal, for the constants above.
    ///
    /// `const`, and it panics on an over-long id — which can only happen at
    /// compile time, because the only caller is a `const` initialiser.
    const fn literal(id: &str) -> Self {
        let src = id.as_bytes();
        assert!(!src.is_empty() && src.len() <= ID_CAP, "a model id must fit in ID_CAP bytes");
        let mut bytes = [0u8; ID_CAP];
        let mut i = 0;
        while i < src.len() {
            bytes[i] = src[i];
            i += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        Self { bytes, len: src.len() as u8 }
    }

    /// A model from any vendor's id.
    ///
    /// Deliberately permissive: artm cannot know another vendor's catalogue,
    /// and refusing an id it merely has not heard of would make every new model
    /// release a bug report. The one thing it refuses is an id that is empty or
    /// will not fit.
    pub fn new(id: &str) -> Result<Self> {
        let id = id.trim();
        if id.is_empty() {
            return Err(Error::Config("a model id cannot be empty".into()));
        }
        let src = id.as_bytes();
        if src.len() > ID_CAP {
            return Err(Error::Config(format!(
                "model id {id:?} is {} bytes; artm holds at most {ID_CAP}",
                src.len()
            )));
        }
        let mut bytes = [0u8; ID_CAP];
        bytes[..src.len()].copy_from_slice(src);
        #[allow(clippy::cast_possible_truncation)]
        Ok(Self { bytes, len: src.len() as u8 })
    }

    /// The exact wire id. Never append a date to it.
    #[must_use]
    pub fn id(&self) -> &str {
        // Only ever written from a `&str`, so this is valid UTF-8 by
        // construction; `from_utf8` rather than an unchecked conversion
        // because this workspace forbids `unsafe` and the check is a memchr.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }

    /// Whether artm has published facts for this model.
    ///
    /// False does not mean the model is wrong — it means artm has no price
    /// list and no parameter table for it, and every accessor below will
    /// answer conservatively rather than guess.
    #[must_use]
    pub fn is_known(&self) -> bool {
        Self::ALL.iter().any(|m| m.id() == self.id())
    }

    /// An Anthropic model id, checked against the published set.
    ///
    /// The check [`Self::new`] deliberately does not make, kept for the one
    /// place it is valuable: a `claude-*` id artm does not recognise is
    /// overwhelmingly a typo or a stale date suffix, and the API answers both
    /// with a 404 that does not say the id was malformed. An id that is not
    /// `claude-*` passes through — pointing the Anthropic wire at a gateway
    /// serving some other model is a legitimate thing to do, and artm is not
    /// the authority on that gateway's catalogue.
    pub fn anthropic_checked(id: &str) -> Result<Self> {
        let model = Self::new(id)?;
        if model.id().starts_with("claude") && !model.is_known() {
            return Err(Error::Config(format!(
                "unknown model {id:?}: expected one of {}, or opus/sonnet/haiku/fable. \
                 (A near-miss id is a 404 whose message does not say the id was wrong.)",
                Self::ALL.map(|m| m.id().to_owned()).join(", ")
            )));
        }
        Ok(model)
    }

    /// Published rates, verified 2026-12-11. `None` for a model artm does not
    /// price, which is every model that is not Anthropic's.
    #[must_use]
    pub fn pricing(&self) -> Option<Pricing> {
        let id = self.id();
        if id == Self::Opus55.id() {
            // $4 / $20 per MTok, cache reads $0.20.
            return Some(Pricing {
                base: Price { input: 4_000, output: 20_000, cache_read: 200 },
                long_context: None,
            });
        }
        if id == Self::Sonnet55.id() {
            // $2 / $10 per MTok, cache reads $0.10.
            return Some(Pricing {
                base: Price { input: 2_000, output: 10_000, cache_read: 100 },
                long_context: None,
            });
        }
        if id == Self::Haiku55.id() {
            // $0.10 / $0.50 per MTok up to a 100K prompt, $0.50 / $2.50 above.
            //
            // The cache-read rate is the one figure here that is NOT published
            // per model; the generic rule is ~0.1x base input, which is $0.01 /
            // MTok = 10 nanodollars. Recorded as a derivation, not as a fact.
            return Some(Pricing {
                base: Price { input: 100, output: 500, cache_read: 10 },
                long_context: Some((100_000, Price { input: 500, output: 2_500, cache_read: 50 })),
            });
        }
        if id == Self::Fable52.id() {
            // $8 / $40 per MTok, cache reads $0.20.
            return Some(Pricing {
                base: Price { input: 8_000, output: 40_000, cache_read: 200 },
                long_context: None,
            });
        }
        None
    }

    /// Context window, in tokens. All four Anthropic models are 1M.
    ///
    /// For an unknown model this is a floor rather than a fact: 128K is smaller
    /// than any current endpoint's window, so a caller budgeting against it
    /// cannot overrun a real one.
    #[must_use]
    pub fn context_window(&self) -> u32 {
        if self.is_known() { 1_000_000 } else { 128_000 }
    }

    /// Ceiling on `max_tokens`. All four Anthropic models are 128K.
    ///
    /// Note that thinking tokens count against it, so a turn cap chosen for the
    /// visible answer alone will truncate mid-thought.
    #[must_use]
    pub fn max_output_tokens(&self) -> u32 {
        if self.is_known() { 128_000 } else { 16_384 }
    }

    /// Shortest prefix that will produce a cache entry.
    ///
    /// Below it a `cache_control` marker is silently ignored, which is why
    /// [`crate::conv::SystemPrompt`] declines to mark a prefix it believes is
    /// too short rather than marking it and hoping.
    #[must_use]
    pub const fn cache_minimum_tokens(&self) -> u32 {
        512
    }

    /// The effort this model runs at when `output_config.effort` is omitted.
    ///
    /// Not uniform, which is the reason artm always sends it explicitly to a
    /// model it knows: the same request would think harder on Sonnet 5.5 than
    /// on Opus 5.5 purely by omission.
    #[must_use]
    pub fn default_effort(&self) -> Effort {
        let id = self.id();
        if id == Self::Sonnet55.id() || id == Self::Fable52.id() {
            Effort::High
        } else {
            Effort::Medium
        }
    }

    /// Whether `thinking: {"type": "disabled"}` is accepted.
    ///
    /// False for every model artm knows, at every effort it uses, and false for
    /// every model it does not — a parameter omitted costs nothing and a
    /// parameter wrongly sent is a 400.
    #[must_use]
    pub const fn accepts_disabled_thinking(&self) -> bool {
        false
    }

    /// Whether `tool_choice` may be `any` or `{type: "tool"}`.
    ///
    /// False for all four: forced tool use is a 400 on this generation. artm
    /// sends `auto` and gets schema-valid arguments from `strict: true`
    /// instead.
    #[must_use]
    pub const fn accepts_forced_tool_choice(&self) -> bool {
        false
    }

    /// Whether the server-side refusal fallback parameter is accepted.
    ///
    /// Haiku 5.5 has no server-side fallback and returns a 400 for a
    /// `fallbacks` list. **An unknown model is `false`**, which is the
    /// important case: the parameter and its beta header are Anthropic's, and
    /// sending either to another vendor's endpoint is a 400 at best.
    #[must_use]
    pub fn accepts_server_side_fallback(&self) -> bool {
        self.is_known() && self.id() != Self::Haiku55.id()
    }

    /// Whether this model's safety classifiers can return
    /// `stop_reason: "refusal"`.
    ///
    /// True for all four. It arrives as an HTTP 200, which is why
    /// [`crate::decision`] checks the stop reason before it looks at any
    /// content.
    #[must_use]
    pub fn can_refuse(&self) -> bool {
        self.is_known()
    }
}

impl Default for Model {
    fn default() -> Self {
        Self::Opus55
    }
}

impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl Eq for Model {}

impl std::hash::Hash for Model {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id().hash(state);
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl fmt::Debug for Model {
    /// The id, because a `[u8; 64]` of mostly zeroes in a log is noise.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Model({:?})", self.id())
    }
}

impl std::str::FromStr for Model {
    type Err = Error;

    /// Accepts the exact wire id, a bare tier name for the current Anthropic
    /// model in that line, and any other vendor's id verbatim.
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "opus" => Self::Opus55,
            "sonnet" => Self::Sonnet55,
            "haiku" => Self::Haiku55,
            "fable" => Self::Fable52,
            // The spellings the enum's `serde` derive used to produce, so a
            // transcript written by an older build still restores. Accepted on
            // the way in and never written on the way out.
            "opus55" => Self::Opus55,
            "sonnet55" => Self::Sonnet55,
            "haiku55" => Self::Haiku55,
            "fable52" => Self::Fable52,
            other => Self::new(other)?,
        })
    }
}

impl TryFrom<String> for Model {
    type Error = Error;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<Model> for String {
    fn from(m: Model) -> Self {
        m.id().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_model_id_is_exactly_the_published_string() {
        assert_eq!(Model::Opus55.id(), "claude-opus-5-5");
        assert_eq!(Model::Sonnet55.id(), "claude-sonnet-5-5");
        assert_eq!(Model::Haiku55.id(), "claude-haiku-5-5");
        assert_eq!(Model::Fable52.id(), "claude-fable-5-2");
    }

    /// A date-suffixed id is the classic stale-training-data mistake and the
    /// API answers it with a 404 that does not say the id was malformed.
    #[test]
    fn no_known_model_id_carries_a_date_suffix() {
        for m in Model::ALL {
            let id = m.id();
            assert!(
                !id.chars().rev().take(8).all(|c| c.is_ascii_digit()),
                "{id} looks date-suffixed"
            );
        }
    }

    /// The check that survived the type becoming open, and the reason it had to
    /// survive somewhere.
    #[test]
    fn a_near_miss_claude_id_is_refused_where_it_is_checked() {
        let e = Model::anthropic_checked("claude-opus-5.5").expect_err("dotted id");
        let msg = e.to_string();
        assert!(msg.contains("claude-opus-5-5"), "{msg}");
        assert!(msg.contains("claude-fable-5-2"), "{msg}");
    }

    /// And the reason the check is scoped to `claude-*` rather than applied to
    /// everything: artm is not the authority on anybody else's catalogue, and a
    /// new model must not need an artm release.
    #[test]
    fn another_vendors_model_id_is_accepted_without_artm_knowing_it() {
        for id in ["gpt-5", "deepseek-reasoner", "llama-4-70b-instruct", "qwen3:32b"] {
            let m = Model::anthropic_checked(id).unwrap_or_else(|e| panic!("{id}: {e}"));
            assert_eq!(m.id(), id);
            assert!(!m.is_known(), "{id} must not claim artm knows it");
            assert_eq!(m.pricing(), None, "{id} must not claim a price");
        }
    }

    /// The parameters that are a 400 at a foreign endpoint must be off for an
    /// unknown model, which is the whole safety property of an open id.
    #[test]
    fn an_unknown_model_opts_out_of_every_anthropic_only_parameter() {
        let m = Model::new("gpt-5").expect("a model");
        assert!(!m.accepts_server_side_fallback(), "the beta header is Anthropic's");
        assert!(!m.accepts_forced_tool_choice());
        assert!(!m.accepts_disabled_thinking());
        assert!(!m.can_refuse(), "a refusal stop reason is a claim about Anthropic's classifiers");
    }

    #[test]
    fn tier_names_resolve_to_the_current_model_in_that_line() {
        assert_eq!("opus".parse::<Model>().unwrap(), Model::Opus55);
        assert_eq!("sonnet".parse::<Model>().unwrap(), Model::Sonnet55);
        assert_eq!("haiku".parse::<Model>().unwrap(), Model::Haiku55);
        assert_eq!("fable".parse::<Model>().unwrap(), Model::Fable52);
    }

    /// A transcript written before this type opened up spelled the model as the
    /// enum's serde name. Those files still have to restore.
    #[test]
    fn the_enums_old_serde_spellings_still_parse() {
        assert_eq!("opus55".parse::<Model>().unwrap(), Model::Opus55);
        assert_eq!("fable52".parse::<Model>().unwrap(), Model::Fable52);
    }

    /// And what is written now is the wire id, which is what a human reading a
    /// transcript header wants to see.
    #[test]
    fn a_model_serialises_as_its_wire_id() {
        let json = serde_json::to_string(&Model::Opus55).expect("serialised");
        assert_eq!(json, "\"claude-opus-5-5\"");
        let back: Model = serde_json::from_str(&json).expect("round trip");
        assert_eq!(back, Model::Opus55);

        let other = Model::new("deepseek-reasoner").expect("a model");
        let json = serde_json::to_string(&other).expect("serialised");
        assert_eq!(json, "\"deepseek-reasoner\"");
        assert_eq!(serde_json::from_str::<Model>(&json).expect("round trip"), other);
    }

    #[test]
    fn the_default_model_is_the_current_opus() {
        assert_eq!(Model::default(), Model::Opus55);
    }

    /// Equality is the id and nothing else, which is what makes the padding
    /// bytes invisible — two models built by different routes must compare
    /// equal.
    #[test]
    fn equality_is_the_id_and_not_the_buffer() {
        let a = Model::Opus55;
        let b = Model::new("claude-opus-5-5").expect("a model");
        assert_eq!(a, b);
        let mut set = std::collections::HashSet::new();
        set.insert(a);
        assert!(set.contains(&b), "and hashing agrees with equality");
    }

    #[test]
    fn an_empty_or_over_long_id_is_refused() {
        assert!(Model::new("").is_err());
        assert!(Model::new("   ").is_err());
        assert!(Model::new(&"x".repeat(ID_CAP + 1)).is_err());
        assert!(Model::new(&"x".repeat(ID_CAP)).is_ok(), "exactly the cap must fit");
    }

    /// Every rate divides evenly at nanodollar scale, which is the premise the
    /// integer ledger rests on.
    #[test]
    fn the_cache_write_premium_is_exact_at_nanodollar_scale() {
        for m in Model::ALL {
            let p = m.pricing().expect("a known model is priced");
            for price in [Some(p.base), p.long_context.map(|(_, q)| q)].into_iter().flatten() {
                assert_eq!(price.input % 4, 0, "{m}: input rate must divide by 4");
                assert_eq!(price.cache_write_5m(), price.input + price.input / 4);
                assert_eq!(price.cache_write_1h(), price.input * 2);
            }
        }
    }

    #[test]
    fn haiku_crosses_into_a_long_context_tier_and_the_others_do_not() {
        let haiku = Model::Haiku55.pricing().expect("priced");
        assert_eq!(haiku.tier_for(100_000).input, 100, "at the threshold, still cheap");
        assert_eq!(haiku.tier_for(100_001).input, 500, "one token over costs 5x");
        for m in [Model::Opus55, Model::Sonnet55, Model::Fable52] {
            let p = m.pricing().expect("priced");
            assert!(p.long_context.is_none(), "{m} has no long-context tier");
            assert_eq!(p.tier_for(999_999), p.base);
        }
    }

    #[test]
    fn each_known_model_pins_its_documented_default_effort() {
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
