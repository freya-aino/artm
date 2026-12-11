//! Configuration in, components out.
//!
//! `artm-config` mirrors four of `artm-shell`'s types field for field rather
//! than importing them — `BudgetConfig`, `JobsConfig`, `InterruptMax`,
//! `LeaseConfig` — so that the schema does not depend on the harness and a
//! field can be renamed on one side without a wire break on the other. The
//! price of that is a conversion, and the conversion is owned here. Every one
//! of these functions is total and pure: a `Config` that passed
//! `validate` converts, and nothing in this module can fail.
//!
//! Three things in here are decisions rather than transcription.
//!
//! **`provider.effort` is the only quality knob, and it is mapped here.**
//! `temperature`, `top_p` and `top_k` are a `400 invalid_request_error` on every
//! model on API version `2026-10-21` and are removed outright on the Claude 5
//! generation, so there is no sampling parameter to plumb. The knob that does
//! exist is `output_config.effort`, which is [`artm_provider::Effort`].
//!
//! This module was written against a schema whose `[provider]` had no `effort`
//! key and a dead `temperature` one, and it therefore pinned
//! [`artm_provider::Model::default_effort`] and documented the absence as a
//! schema gap. The gap was closed on main by `06d13cb`, which replaced
//! `provider.temperature` with `provider.effort`. So the conversion now reads
//! the user's choice, and [`effort`] is the one-to-one map from
//! [`artm_config::EffortLevel`] onto [`artm_provider::Effort`] — total, so
//! adding a level to either enum is a compile error here rather than a silent
//! downgrade.
//!
//! **`provider.retry.request_timeout` becomes an inactivity deadline, not a
//! total one.** See ADR-0029 in `SPEC.md`. The config comment calls it a
//! deadline for one request including streaming; `AnthropicConfig` deliberately
//! exposes an inactivity deadline plus a connect timeout instead, because a hard
//! total kills a legitimately long `max`-effort turn and the only thing that
//! distinguishes such a turn from a dead socket is that bytes keep arriving. The
//! total bound a user wants still exists: it is `run.stalled_after`, which
//! produces [`artm_core::TaskState::Stalled`] — a state they can see and answer
//! — rather than a killed turn they cannot.
//!
//! **`shell.turn_deadline` and `shell.interrupt_max` have no home in
//! `artm_shell::ShellConfig`.** `AgentShell` bounds a turn only by
//! `async_after`, which *detaches* rather than interrupts, and its interrupt
//! ladder escalates to `Kill` with no ceiling. So both land in
//! [`TurnPolicy`] here and are enforced by this crate's loop. See
//! `README.md` § Rough edges.

use std::time::Duration;

use artm_config::schema::{
    BudgetConfig, EffortLevel, InterruptMax, JobsConfig, LeaseConfig, ProviderConfig, RunConfig,
};
use artm_config::Config;
use artm_provider::{AnthropicConfig, Effort, Model, RetryPolicy};
use artm_shell::{Budget, InterruptLevel, JobPolicy, ShellConfig};

use crate::limits::Limits;

/// `BudgetConfig` → `Budget`.
///
/// `Bytes::as_usize` saturates rather than wrapping, which is the right
/// direction: a 32-bit build clamps a 5 GiB budget to `usize::MAX` and then
/// fails the budget's own `validate`, instead of silently keeping 1 KiB.
#[must_use]
pub fn budget(cfg: &BudgetConfig) -> Budget {
    Budget {
        head_bytes: cfg.head_bytes.as_usize(),
        tail_bytes: cfg.tail_bytes.as_usize(),
        max_lines: cfg.max_lines,
        spill_bytes: cfg.spill_bytes.0,
    }
}

/// `JobsConfig` → `JobPolicy`.
#[must_use]
pub fn job_policy(cfg: &JobsConfig) -> JobPolicy {
    JobPolicy { max_detached: cfg.max_detached, max_lifetime: cfg.max_lifetime.to_duration() }
}

/// `InterruptMax` → the highest rung of the ladder that may be used.
#[must_use]
pub const fn interrupt_ceiling(max: InterruptMax) -> InterruptLevel {
    match max {
        InterruptMax::Int => InterruptLevel::Int,
        InterruptMax::Quit => InterruptLevel::Quit,
        InterruptMax::Term => InterruptLevel::Term,
        InterruptMax::Kill => InterruptLevel::Kill,
    }
}

/// How the run's shell is shared with the human looking at it.
///
/// `artm-shell` has the *mechanism* — [`artm_shell::Holder`],
/// [`artm_shell::HumanInterlude`] and the two byte caps — but no policy struct
/// to convert `artm_config::LeaseConfig` into, so the policy lives here. Three
/// of the four fields are decisions only the run loop can act on: whether to
/// grant the lease at all, when to take it back, and whether to tell the model
/// what happened while it was not driving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeasePolicy {
    pub human_may_take: bool,
    /// `None` for `"never"`: a forgotten attach then stalls the run, which is
    /// what the user asked for.
    pub idle_release: Option<Duration>,
    pub report_interlude: bool,
    /// Cap on the interlude block handed to the model. Clamped to
    /// [`artm_shell::lease::MAX_INTERLUDE_OUTPUT`], because that is the cap
    /// `HumanInterlude::to_prompt_block` actually applies and a configured value
    /// above it would be a promise this crate cannot keep.
    pub interlude_max: usize,
}

impl LeasePolicy {
    #[must_use]
    pub fn from_config(cfg: &LeaseConfig) -> Self {
        Self {
            human_may_take: cfg.human_may_take,
            idle_release: (!cfg.idle_release.is_never()).then(|| cfg.idle_release.to_duration()),
            report_interlude: cfg.report_interlude,
            interlude_max: cfg
                .interlude_max
                .as_usize()
                .min(artm_shell::lease::MAX_INTERLUDE_OUTPUT),
        }
    }
}

impl Default for LeasePolicy {
    fn default() -> Self {
        Self::from_config(&LeaseConfig::default())
    }
}

/// What bounds one turn, as opposed to what bounds the whole run.
///
/// Both fields are config keys with nowhere to go in `artm-shell`: it bounds a
/// turn only by `async_after` (a *detach*, not an interrupt) and its ladder has
/// no ceiling. The loop in [`crate::turn`] applies these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnPolicy {
    /// How long one command may run before artm interrupts it. `None` for
    /// `"never"`.
    pub deadline: Option<Duration>,
    /// The highest rung artm will climb to when it does.
    pub interrupt_ceiling: InterruptLevel,
    /// A turn still running after this is [`artm_core::TaskState::Stalled`].
    /// `None` for `"never"`.
    pub stalled_after: Option<Duration>,
}

impl Default for TurnPolicy {
    fn default() -> Self {
        Self::from_config(&artm_config::schema::ShellConfig::default(), &RunConfig::default())
    }
}

impl TurnPolicy {
    #[must_use]
    pub fn from_config(shell: &artm_config::schema::ShellConfig, run: &RunConfig) -> Self {
        Self {
            deadline: (!shell.turn_deadline.is_never()).then(|| shell.turn_deadline.to_duration()),
            interrupt_ceiling: interrupt_ceiling(shell.interrupt_max),
            stalled_after: (!run.stalled_after.is_never())
                .then(|| run.stalled_after.to_duration()),
        }
    }
}

/// `artm_config::ShellConfig` → `artm_shell::ShellConfig`.
///
/// Four of the eight keys cross; the other four are `turn_deadline` and
/// `interrupt_max` (which become a [`TurnPolicy`]), `budget` (which is a
/// per-turn argument rather than shell state) and `lease` (a [`LeasePolicy`]).
#[must_use]
pub fn shell_config(cfg: &artm_config::schema::ShellConfig) -> ShellConfig {
    ShellConfig {
        stdin_grace: cfg.stdin_grace.to_duration(),
        interrupt_step: cfg.interrupt_step.to_duration(),
        degrade_after_prompts: cfg.degrade_after_prompts,
        jobs: job_policy(&cfg.jobs),
    }
}

/// `provider.retry` → `artm_provider::RetryPolicy`.
///
/// `respect_retry_after` has no field on the provider's policy: the rails always
/// honour a `retry-after`, capped by `max_retry_after`. Turning the honouring
/// *off* would mean ignoring the server's own statement of its limits, so the
/// closest honest mapping is to cap it at `max_backoff` rather than to drop it.
#[must_use]
pub fn retry_policy(cfg: &artm_config::schema::RetryConfig) -> RetryPolicy {
    RetryPolicy {
        max_attempts: cfg.max_attempts,
        base: cfg.initial_backoff.to_duration(),
        max_backoff: cfg.max_backoff.to_duration(),
        max_retry_after: if cfg.respect_retry_after {
            // The provider's own default ceiling, which exists so a header
            // asking for twenty minutes surfaces as a stalled run rather than a
            // silent twenty-minute sleep inside a turn.
            RetryPolicy::default().max_retry_after.max(cfg.max_backoff.to_duration())
        } else {
            cfg.max_backoff.to_duration()
        },
    }
}

/// `[provider]` → `AnthropicConfig`, or a config error naming the problem.
///
/// Errors rather than warns on an unknown model id: a near-miss like
/// `claude-opus-5.5` is a 404 at the API with a message that reveals nothing,
/// and `Model::from_str` names the alternatives. `artm-config` only *warns*
/// about an unknown id because a provider outlives this list; by the time a
/// request is being built, there is no request to build.
/// `artm-config`'s effort level as `artm-provider`'s.
///
/// Two enums with the same five variants, mapped by hand rather than by a
/// numeric cast or a string round-trip. The schema crate does not depend on the
/// provider crate -- that is the same separation the four mirrored `artm-shell`
/// types exist for -- so one of them has to own the map, and a total `match` is
/// what makes a level added on either side a compile error here instead of a
/// silent downgrade to `high`.
#[must_use]
pub const fn effort_of(level: EffortLevel) -> Effort {
    match level {
        EffortLevel::Low => Effort::Low,
        EffortLevel::Medium => Effort::Medium,
        EffortLevel::High => Effort::High,
        EffortLevel::XHigh => Effort::XHigh,
        EffortLevel::Max => Effort::Max,
    }
}

pub fn anthropic_config(cfg: &ProviderConfig) -> artm_core::Result<AnthropicConfig> {
    let model: Model = cfg.model.parse()?;
    let mut out = AnthropicConfig {
        model,
        // The user's choice, pinned explicitly rather than left to the server.
        // `provider.effort` defaults to `high` in the schema, so this is never
        // the absence of a decision -- see the module docs.
        effort: Some(effort(cfg)),
        max_tokens: cfg.max_tokens,
        retry: retry_policy(&cfg.retry),
        ..AnthropicConfig::default()
    };
    if let Some(url) = &cfg.base_url {
        out.base_url = url.clone();
    }
    // ADR-0029: a total deadline becomes an inactivity deadline. The connect
    // timeout keeps its own short bound -- a TCP handshake that has not
    // completed in ten seconds is not a long turn -- but never exceeds the
    // configured deadline, because a user who asked for 2s did not ask to wait
    // ten for a connection.
    out.inactivity_timeout = cfg.retry.request_timeout.to_duration();
    out.connect_timeout = out.connect_timeout.min(out.inactivity_timeout);
    out.validate().map_err(artm_core::Error::Config)?;
    Ok(out)
}

/// The effort that will be sent, for a status line that wants to show it.
///
/// `anthropic_config` calls this same function rather than mapping the level
/// itself, so what the status line shows and what the request carries cannot
/// drift apart.
///
/// It used to read `cfg.model.parse::<Model>().map_or(Effort::Medium,
/// Model::default_effort)`, from a schema with no `effort` key: the effort came
/// from the model, and an unparseable model id quietly became `medium`. Both
/// halves of that are gone. The level is the user's, and it does not depend on
/// the model parsing.
#[must_use]
pub const fn effort(cfg: &ProviderConfig) -> Effort {
    effort_of(cfg.effort)
}

/// Everything one run needs from a configuration, converted once.
///
/// Built at run start and then immutable, so a configuration reload cannot
/// change a budget under a turn that is already in flight. That is the same
/// reason `artm-config`'s reload is atomic: a half-applied configuration is
/// worse than a stale one.
#[derive(Debug, Clone)]
pub struct RunSettings {
    pub budget: Budget,
    pub shell: ShellConfig,
    pub turn: TurnPolicy,
    pub lease: LeasePolicy,
    pub limits: Limits,
    /// How many runs may hold a turn slot at once.
    pub max_concurrent: usize,
    /// What a failed turn does to the run.
    pub on_failure: artm_config::FailurePolicy,
    /// How many times a provider-level failure may restart a turn.
    pub retry_turns: u32,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl RunSettings {
    #[must_use]
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            budget: budget(&cfg.shell.budget),
            shell: shell_config(&cfg.shell),
            turn: TurnPolicy::from_config(&cfg.shell, &cfg.run),
            lease: LeasePolicy::from_config(&cfg.shell.lease),
            limits: Limits::from_config(&cfg.run),
            max_concurrent: cfg.run.max_concurrent,
            on_failure: cfg.run.on_failure,
            retry_turns: cfg.run.retry_turns,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_budget_survives_the_trip_through_config() {
        // The mirror has to be exact, or a user who changed nothing would get a
        // different budget from the one artm-shell documents.
        assert_eq!(budget(&BudgetConfig::default()), Budget::default());
    }

    #[test]
    fn the_default_job_policy_survives_the_trip_through_config() {
        assert_eq!(job_policy(&JobsConfig::default()), JobPolicy::default());
    }

    #[test]
    fn the_default_shell_config_survives_the_trip_through_config() {
        let converted = shell_config(&artm_config::schema::ShellConfig::default());
        assert_eq!(converted, ShellConfig::default());
    }

    #[test]
    fn every_interrupt_ceiling_names_a_rung_of_the_ladder() {
        assert_eq!(interrupt_ceiling(InterruptMax::Int), InterruptLevel::Int);
        assert_eq!(interrupt_ceiling(InterruptMax::Quit), InterruptLevel::Quit);
        assert_eq!(interrupt_ceiling(InterruptMax::Term), InterruptLevel::Term);
        assert_eq!(interrupt_ceiling(InterruptMax::Kill), InterruptLevel::Kill);
    }

    #[test]
    fn a_never_lease_release_is_none_rather_than_a_three_hundred_million_year_timer() {
        let cfg = LeaseConfig { idle_release: artm_config::Millis::NEVER, ..LeaseConfig::default() };
        assert_eq!(LeasePolicy::from_config(&cfg).idle_release, None);
        assert!(LeasePolicy::default().idle_release.is_some());
    }

    #[test]
    fn the_interlude_cap_is_clamped_to_what_artm_shell_will_actually_honour() {
        let cfg = LeaseConfig {
            interlude_max: artm_config::Bytes(64 * 1024 * 1024),
            ..LeaseConfig::default()
        };
        assert_eq!(
            LeasePolicy::from_config(&cfg).interlude_max,
            artm_shell::lease::MAX_INTERLUDE_OUTPUT,
            "a configured cap above the one the renderer applies is a promise artm cannot keep"
        );
    }

    /// This replaces `the_provider_conversion_never_reads_temperature`, which
    /// asserted that two `ProviderConfig`s differing only in `temperature`
    /// produced the same request. That test cannot be written any more, and for
    /// the best possible reason: `06d13cb` deleted the field, so there is no
    /// longer a dial to be wired to nothing. What needs pinning now is the
    /// opposite property -- that the knob which *does* exist is actually read.
    #[test]
    fn the_configured_effort_reaches_the_request() {
        for (level, want) in [
            (EffortLevel::Low, Effort::Low),
            (EffortLevel::Medium, Effort::Medium),
            (EffortLevel::High, Effort::High),
            (EffortLevel::XHigh, Effort::XHigh),
            (EffortLevel::Max, Effort::Max),
        ] {
            let cfg = ProviderConfig { effort: level, ..ProviderConfig::default() };
            let out = anthropic_config(&cfg).expect("a valid provider config");
            assert_eq!(
                out.effort(),
                want,
                "provider.effort = {level:?} must reach the request as {want:?}"
            );
            assert_eq!(
                effort(&cfg),
                out.effort(),
                "the status line must show what the request carries"
            );
        }
    }

    /// The schema's default is `high`, one level above what Claude Opus 5.5
    /// picks on its own, and that choice is deliberate -- a turn decision is
    /// dearer to get wrong than a paragraph. A default that silently became the
    /// model's own would spend less thinking than the config promises.
    #[test]
    fn the_default_config_asks_for_high_effort_rather_than_the_models_own() {
        let out = anthropic_config(&ProviderConfig::default()).expect("the default config");
        assert_eq!(out.effort(), Effort::High);
    }

    #[test]
    fn a_near_miss_model_id_is_a_config_error_rather_than_a_404_at_three_in_the_morning() {
        let cfg = ProviderConfig { model: "claude-opus-5.5".into(), ..ProviderConfig::default() };
        let e = anthropic_config(&cfg).expect_err("a near miss must not reach the API");
        assert!(matches!(e, artm_core::Error::Config(_)), "{e:?}");
    }

    /// ADR-0029. The config key is a total deadline on paper; it becomes an
    /// inactivity deadline, because a total one kills a long high-effort turn.
    #[test]
    fn the_request_timeout_becomes_an_inactivity_deadline_not_a_total_one() {
        let cfg = ProviderConfig::default();
        let a = anthropic_config(&cfg).expect("valid");
        assert_eq!(a.inactivity_timeout, cfg.retry.request_timeout.to_duration());
        assert!(a.connect_timeout < a.inactivity_timeout, "a handshake is not a long turn");
    }

    #[test]
    fn a_request_timeout_shorter_than_the_connect_timeout_shortens_the_connect_timeout() {
        let cfg = ProviderConfig {
            retry: artm_config::schema::RetryConfig {
                request_timeout: artm_config::Millis(2_000),
                ..artm_config::schema::RetryConfig::default()
            },
            ..ProviderConfig::default()
        };
        let a = anthropic_config(&cfg).expect("valid");
        assert_eq!(a.connect_timeout, Duration::from_secs(2));
    }

    #[test]
    fn the_retry_policy_mirrors_the_configured_attempts_and_backoff() {
        let cfg = artm_config::schema::RetryConfig::default();
        let p = retry_policy(&cfg);
        assert_eq!(p.max_attempts, cfg.max_attempts);
        assert_eq!(p.base, cfg.initial_backoff.to_duration());
        assert_eq!(p.max_backoff, cfg.max_backoff.to_duration());
        p.validate().expect("a converted default policy is valid");
    }

    #[test]
    fn declining_to_respect_retry_after_caps_it_at_the_local_backoff_rather_than_ignoring_it() {
        let cfg = artm_config::schema::RetryConfig {
            respect_retry_after: false,
            ..artm_config::schema::RetryConfig::default()
        };
        assert_eq!(retry_policy(&cfg).max_retry_after, cfg.max_backoff.to_duration());
    }

    #[test]
    fn a_default_config_converts_to_the_documented_defaults() {
        let s = RunSettings::default();
        assert_eq!(s.max_concurrent, 4);
        assert_eq!(s.limits.max_turns, Some(200));
        assert_eq!(s.limits.max_wall, Some(Duration::from_secs(4 * 3600)));
        assert_eq!(s.limits.max_tokens, Some(2_000_000));
        assert_eq!(s.turn.interrupt_ceiling, InterruptLevel::Kill);
        assert_eq!(s.turn.deadline, Some(Duration::from_secs(600)));
    }
}
