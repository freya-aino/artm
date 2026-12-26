//! The ceilings that were reported and are now enforced.
//!
//! `artm-provider`'s [`artm_provider::Ledger`] counts turns and tokens
//! honestly and refuses nothing: its own README names this as the
//! main thing missing and says the decision function belongs there while
//! enforcement belongs here. This module is the enforcement. It is a **pure
//! function** of three numbers — turns taken, wall time elapsed, tokens spent —
//! against three configured ceilings, with no clock of its own: the caller
//! passes `now`, which is what makes every rule here testable in microseconds.
//!
//! ## Where the check happens, and why it is before the call
//!
//! [`Limits::check`] runs **before** the provider call, never after. Checking
//! after would mean the thousandth turn is paid for and then discarded, and a
//! token ceiling that is only noticed once it has been crossed is a ceiling that
//! has not been enforced. The consequence is that a run stops at `max_turns`
//! turns taken rather than at `max_turns + 1` attempted, which is also what the
//! config comment says: *"Turns one run may take before artm stops it."*
//!
//! ## Which state a stopped run lands in
//!
//! `Failed`, with a reason naming the key to raise. See ADR-0028. The two
//! alternatives were both worse: `AwaitingInput` would claim the model asked
//! something when it did not, and the whole point of the pivot is that
//! `AwaitingInput` is a fact; and `Stalled` means "a turn has been running far
//! past any reasonable deadline", which is false of a run that hit a turn count
//! while making perfectly good progress.
//!
//! `max_tokens` is counted against [`artm_provider::Usage::prompt_tokens`] plus output, not
//! against `input_tokens`: a run that has been going for hours and reports 4K
//! input tokens is not cheap, it is cached, and billing a ceiling against the
//! uncached remainder would make a long run effectively unbounded.
//!
//! ## Where the running total lives
//!
//! On the [`crate::Run`], not on the provider's ledger. A provider is rebuilt
//! by `/key`, by a vendor switch and by a restart, and each new one starts
//! with an empty ledger; a ceiling read off it reset every time. So the run
//! adds what each call cost ([`Spent::absorb`]) and writes the total to
//! [`SPEND_FILE`] in its run directory after every call. A resumed run seeds
//! its counters from that file — turns, tokens and wall time — so a run that
//! crashes and is resumed over and over still meets its ceilings.

use std::path::{Path, PathBuf};
use std::time::Duration;

use artm_config::schema::RunConfig;
use artm_provider::Ledger;
use serde::{Deserialize, Serialize};

/// The three ceilings on one run.
///
/// `None` means "no ceiling", which is how `"never"` and `Millis::NEVER` arrive
/// from configuration. `run.max_turns` and `run.max_tokens` cannot be `"never"`
/// in the schema — an unbounded run is an unbounded bill — but the type admits
/// it so a caller building `Limits` by hand for a one-off is not forced to
/// invent a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Limits {
    pub max_turns: Option<u32>,
    pub max_wall: Option<Duration>,
    pub max_tokens: Option<u64>,
}

impl Limits {
    /// No ceilings at all. For a test, or a caller who means it.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self { max_turns: None, max_wall: None, max_tokens: None }
    }

    #[must_use]
    pub fn from_config(cfg: &RunConfig) -> Self {
        Self {
            max_turns: Some(cfg.max_turns),
            max_wall: (!cfg.max_wall.is_never()).then(|| cfg.max_wall.to_duration()),
            max_tokens: Some(cfg.max_tokens),
        }
    }

    /// Whether another turn may be taken.
    ///
    /// All three ceilings are evaluated and the **first exceeded in this order**
    /// is reported: turns, wall, tokens. One is reported rather than all three,
    /// unlike the refusal lists in `artm-sandbox` and `artm-worktree`, and the
    /// difference is deliberate — those describe a configuration the user must
    /// fix, where hiding the second problem wastes a round trip, while this
    /// describes a run that is over, where the second number crossing at the
    /// same moment adds nothing to the decision.
    #[must_use]
    pub fn check(&self, spent: &Spent) -> Option<LimitStop> {
        if let Some(max) = self.max_turns
            && spent.turns >= max
        {
            return Some(LimitStop::Turns { taken: spent.turns, max });
        }
        if let Some(max) = self.max_wall
            && spent.elapsed >= max
        {
            return Some(LimitStop::Wall { elapsed: spent.elapsed, max });
        }
        if let Some(max) = self.max_tokens
            && spent.tokens >= max
        {
            return Some(LimitStop::Tokens { used: spent.tokens, max });
        }
        None
    }
}

/// What a run has used so far.
///
/// A plain snapshot rather than a borrow of the ledger, so [`Limits::check`]
/// stays a pure function of three numbers and a test does not have to build a
/// `Ledger` to assert on a wall-clock rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Spent {
    pub turns: u32,
    pub elapsed: Duration,
    pub tokens: u64,
}

impl Spent {
    /// Read a ledger, counting the whole prompt rather than the uncached part.
    #[must_use]
    pub fn from_ledger(ledger: &Ledger, elapsed: Duration) -> Self {
        Self {
            // Calls that produced no usage still cost time and attempts, so a
            // run that cannot reach the service does not retry for ever.
            turns: ledger.turns.saturating_add(ledger.failed_turns),
            elapsed,
            tokens: ledger.usage.prompt_tokens().saturating_add(ledger.usage.output_tokens),
        }
    }

    /// Add what one provider call cost: the difference between the provider's
    /// ledger before the call and after it.
    ///
    /// A difference rather than the ledger itself, because the ledger belongs
    /// to a provider and a provider does not live as long as a run: `/key`, a
    /// vendor switch and a restart all build a new one with an empty ledger,
    /// and a ceiling read off that would reset every time. The run keeps the
    /// running total; the provider only says what each call added.
    pub fn absorb(&mut self, before: &Ledger, after: &Ledger) {
        let call = Self::from_ledger(after, Duration::ZERO);
        let prior = Self::from_ledger(before, Duration::ZERO);
        self.turns = self.turns.saturating_add(call.turns.saturating_sub(prior.turns));
        self.tokens = self.tokens.saturating_add(call.tokens.saturating_sub(prior.tokens));
    }

    /// Read what a run had spent before this process, from its run directory.
    ///
    /// `None` when there is no record — a run from before this file existed,
    /// or one that never made a call. A record that exists and cannot be read
    /// is an error: resuming at zero is the failure this file exists to stop,
    /// because a crash loop would otherwise never reach its ceiling.
    pub fn read(run_dir: &Path) -> artm_core::Result<Option<Self>> {
        let path = spend_path(run_dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(artm_core::Error::Io(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", path.display()),
                )));
            }
        };
        let record: SpendRecord = serde_json::from_str(&text)
            .map_err(|e| artm_core::Error::Config(format!("{}: {e}", path.display())))?;
        if record.version != SPEND_VERSION {
            return Err(artm_core::Error::Config(format!(
                "{} is version {}; this build understands {SPEND_VERSION}, and resuming a run \
                 with its spend forgotten would reset its ceilings",
                path.display(),
                record.version
            )));
        }
        Ok(Some(Self {
            turns: record.turns,
            tokens: record.tokens,
            elapsed: Duration::from_millis(record.elapsed_ms),
        }))
    }

    /// Write this record into `run_dir`, atomically: a new file renamed over
    /// the old one, so a crash mid-write leaves the previous record rather
    /// than half of this one.
    ///
    /// The file sits directly in the run directory, which is host-only: the
    /// sandbox can write `home/` and `shell/` beneath it and nothing else, so
    /// an agent cannot lower its own spend.
    pub fn write(&self, run_dir: &Path) -> artm_core::Result<()> {
        let record = SpendRecord {
            version: SPEND_VERSION,
            turns: self.turns,
            tokens: self.tokens,
            elapsed_ms: u64::try_from(self.elapsed.as_millis()).unwrap_or(u64::MAX),
        };
        let body = serde_json::to_string(&record)
            .map_err(|e| artm_core::Error::Config(format!("spend could not be rendered: {e}")))?;
        let path = spend_path(run_dir);
        let tmp = run_dir.join(format!("{SPEND_FILE}.tmp"));
        let io = |e: std::io::Error, p: &Path| {
            artm_core::Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", p.display())))
        };
        // Removed first, so a symlink left at the temporary name is replaced
        // rather than followed.
        let _ = std::fs::remove_file(&tmp);
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| io(e, &tmp))?;
            f.write_all(body.as_bytes()).map_err(|e| io(e, &tmp))?;
            f.sync_all().map_err(|e| io(e, &tmp))?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| io(e, &path))
    }
}

/// The file a run's spend is kept in, inside its run directory.
pub const SPEND_FILE: &str = "spend.json";

/// The schema this build writes and understands.
pub const SPEND_VERSION: u32 = 1;

/// Where a run's spend record lives.
#[must_use]
pub fn spend_path(run_dir: &Path) -> PathBuf {
    run_dir.join(SPEND_FILE)
}

/// [`Spent`] as it is written down.
#[derive(Debug, Serialize, Deserialize)]
struct SpendRecord {
    version: u32,
    turns: u32,
    tokens: u64,
    elapsed_ms: u64,
}

/// Which ceiling stopped the run.
///
/// Carries the numbers because the message has to be actionable: "this run took
/// 200 turns, which is `run.max_turns`" tells the user both what happened and
/// which key to change, and a bare "limit exceeded" tells them to go reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitStop {
    Turns { taken: u32, max: u32 },
    Wall { elapsed: Duration, max: Duration },
    Tokens { used: u64, max: u64 },
}

impl LimitStop {
    /// The configuration key to raise.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        match self {
            Self::Turns { .. } => "run.max_turns",
            Self::Wall { .. } => "run.max_wall",
            Self::Tokens { .. } => "run.max_tokens",
        }
    }
}

impl std::fmt::Display for LimitStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Turns { taken, max } => write!(
                f,
                "this run has taken {taken} turns, which is run.max_turns = {max}. \
                 An agent that cannot finish is the characteristic failure of an agent with \
                 a shell; raise run.max_turns or answer the run with narrower instructions."
            ),
            Self::Wall { elapsed, max } => write!(
                f,
                "this run has been going for {}s, which is run.max_wall = {}s.",
                elapsed.as_secs(),
                max.as_secs()
            ),
            Self::Tokens { used, max } => write!(
                f,
                "this run has spent {used} tokens, which is run.max_tokens = {max}. \
                 That is the whole prompt plus output, so a cached run is not a cheap one."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_provider::{Model, TurnSpend, Usage};

    fn limits() -> Limits {
        Limits::from_config(&RunConfig::default())
    }

    #[test]
    fn the_configured_defaults_are_two_hundred_turns_four_hours_and_two_million_tokens() {
        let l = limits();
        assert_eq!(l.max_turns, Some(200));
        assert_eq!(l.max_wall, Some(Duration::from_secs(4 * 3600)));
        assert_eq!(l.max_tokens, Some(2_000_000));
    }

    #[test]
    fn a_run_under_every_ceiling_may_take_another_turn() {
        let spent = Spent { turns: 199, elapsed: Duration::from_secs(10), tokens: 1 };
        assert_eq!(limits().check(&spent), None);
    }

    /// The ceiling is checked before the call, so the two hundredth turn is the
    /// last one taken rather than the first one wasted.
    #[test]
    fn the_turn_ceiling_stops_the_run_before_paying_for_the_turn_that_crosses_it() {
        let spent = Spent { turns: 200, ..Spent::default() };
        let stop = limits().check(&spent).expect("the ceiling bites");
        assert_eq!(stop, LimitStop::Turns { taken: 200, max: 200 });
        assert_eq!(stop.key(), "run.max_turns");
    }

    #[test]
    fn the_wall_clock_ceiling_stops_a_run_that_is_still_making_progress() {
        let spent = Spent { turns: 3, elapsed: Duration::from_secs(4 * 3600), tokens: 0 };
        let stop = limits().check(&spent).expect("the ceiling bites");
        assert!(matches!(stop, LimitStop::Wall { .. }), "{stop:?}");
        assert_eq!(stop.key(), "run.max_wall");
    }

    #[test]
    fn the_token_ceiling_counts_the_whole_prompt_and_not_the_uncached_remainder() {
        let mut ledger = Ledger::default();
        ledger.record(TurnSpend::new(
            Model::Opus55,
            Usage {
                input_tokens: 4_000,
                output_tokens: 1_000,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 1_996_000,
            },
        ));
        let spent = Spent::from_ledger(&ledger, Duration::ZERO);
        assert_eq!(spent.tokens, 2_001_000, "a cached run is not a cheap run");
        let stop = limits().check(&spent).expect("two million tokens is two million tokens");
        assert_eq!(stop.key(), "run.max_tokens");
    }

    #[test]
    fn a_call_that_produced_no_usage_still_counts_as_a_turn_taken() {
        let mut ledger = Ledger::default();
        ledger.record_failure();
        ledger.record_failure();
        let spent = Spent::from_ledger(&ledger, Duration::ZERO);
        assert_eq!(spent.turns, 2, "a run that cannot reach the service must still stop");
    }

    #[test]
    fn the_turn_ceiling_is_reported_before_the_token_ceiling_when_both_are_crossed() {
        let spent = Spent { turns: 500, elapsed: Duration::from_secs(99_999), tokens: 9_000_000 };
        let stop = limits().check(&spent).expect("something bites");
        assert_eq!(stop.key(), "run.max_turns", "one reason, the cheapest one to act on");
    }

    #[test]
    fn an_unbounded_limit_set_never_stops_a_run() {
        let spent = Spent { turns: u32::MAX, elapsed: Duration::MAX, tokens: u64::MAX };
        assert_eq!(Limits::unbounded().check(&spent), None);
    }

    #[test]
    fn a_never_wall_clock_is_no_ceiling_at_all() {
        let cfg = RunConfig { max_wall: artm_config::Millis::NEVER, ..RunConfig::default() };
        assert_eq!(Limits::from_config(&cfg).max_wall, None);
    }

    /// A rebuilt provider starts with an empty ledger; the run's total only
    /// ever gains what each call added.
    #[test]
    fn absorbing_a_call_adds_its_difference_and_survives_a_fresh_ledger() {
        let usage = Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() };
        let mut spent = Spent::default();
        let mut ledger = Ledger::default();
        let before = ledger.clone();
        ledger.record(TurnSpend::new(Model::Opus55, usage));
        spent.absorb(&before, &ledger);
        // A new provider: its ledger starts at zero again.
        let mut fresh = Ledger::default();
        let before = fresh.clone();
        fresh.record_failure();
        spent.absorb(&before, &fresh);
        assert_eq!(spent.turns, 2);
        assert_eq!(spent.tokens, 110);
    }

    #[test]
    fn spend_written_to_a_run_directory_reads_back() {
        let dir = std::env::temp_dir().join(format!("artm-spend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        assert_eq!(Spent::read(&dir).expect("absent is fine"), None);
        let spent = Spent { turns: 7, elapsed: Duration::from_millis(12_345), tokens: 9_000 };
        spent.write(&dir).expect("write");
        spent.write(&dir).expect("and again, over the first");
        assert_eq!(Spent::read(&dir).expect("read"), Some(spent));
        assert!(!dir.join("spend.json.tmp").exists(), "the temporary was renamed away");
        std::fs::write(spend_path(&dir), "{").expect("corrupt it");
        assert!(Spent::read(&dir).is_err(), "a damaged record is an error, not a reset");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_limit_stop_names_the_key_to_raise() {
        let stops = [
            LimitStop::Turns { taken: 1, max: 1 },
            LimitStop::Wall { elapsed: Duration::ZERO, max: Duration::ZERO },
            LimitStop::Tokens { used: 1, max: 1 },
        ];
        for s in stops {
            let text = s.to_string();
            assert!(text.contains(s.key()), "{text}");
        }
    }
}
