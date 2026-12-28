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

use artm_config::Config;
use artm_config::schema::{
    BudgetConfig, EffortLevel, InterruptMax, JobsConfig, LeaseConfig, ProviderConfig, RunConfig,
};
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
/// `artm-shell` bounds a turn only by `async_after` (a *detach*, not an
/// interrupt), so the deadline is this crate's to enforce: the loop in
/// [`crate::turn`] applies it, and [`crate::DriverShell`] interrupts at `Int`
/// and lets the shell's ladder climb no higher than `interrupt_ceiling`, which
/// it hands over through `AgentShell::interrupt_up_to`.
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
            stalled_after: (!run.stalled_after.is_never()).then(|| run.stalled_after.to_duration()),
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
        // Not configuration: a fact about the sandbox the shell will run in,
        // which `lifecycle::plan_shell` sets from the profile it builds. Until
        // then, the safe reading -- pids are not host pids.
        host_pids: false,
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

/// Everything about *where* a turn is sent, resolved from the configuration.
///
/// One function answers it, because the question has three settings in it that
/// have to agree — the wire, the endpoint and the credential — and three
/// settings that have to agree are three chances to disagree. The precedence
/// is the same in every field and is the obvious one: **what the user wrote
/// explicitly beats what the vendor implies, and the vendor beats the
/// default.** A gateway on `localhost` serving Anthropic's shape is then
/// expressible, and so is Azure, which has no shared endpoint at all.
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub wire: artm_provider::Wire,
    pub base_url: String,
    pub model: artm_provider::Model,
    /// Where the key comes from, or `None` when this endpoint wants none.
    ///
    /// `None` is a *resolution* and not an absence of one: a vendor the
    /// catalogue marks `needs_key = false` is a local server, and the only
    /// honest answer to "which credential" there is "no credential". It was a
    /// plain `CredentialSource` once, and because the type could not say that,
    /// the fallback below said `ANTHROPIC_API_KEY` instead -- which is how
    /// `/vendor ollama` on a machine with that variable set came to put a real
    /// Anthropic key in an `Authorization` header bound for `localhost`.
    pub credential: Option<artm_config::CredentialSource>,
    /// The catalogue entry this came from, if a vendor was named.
    ///
    /// Owned rather than borrowed because the catalogue is now built from the
    /// configuration — `[[provider.vendors]]` adds to it — so there is no
    /// `&'static` table for this to point into. See `artm_provider::vendor`.
    pub vendor: Option<artm_provider::Vendor>,
}

/// Resolve the provider settings, or say which one is wrong.
pub fn resolve_provider(cfg: &ProviderConfig) -> artm_core::Result<ResolvedProvider> {
    resolve_provider_in(cfg, None)
}

/// [`resolve_provider`], told where artm keeps its own files.
///
/// `paths` is `Some` for a process that may fall back to a credential artm
/// wrote itself -- see the credential rule below. `None` keeps the resolution
/// to the configuration and the environment alone, which is what a caller
/// wants when it is answering "what does this file say" rather than "what
/// would a run use".
pub fn resolve_provider_in(
    cfg: &ProviderConfig,
    paths: Option<&artm_config::Paths>,
) -> artm_core::Result<ResolvedProvider> {
    use artm_config::schema::ProviderKind;

    // The catalogue is artm's table plus the user's own entries, so it is built
    // from the configuration being resolved rather than read out of a global.
    // That is what makes `provider.vendor = "lumo"` work with nothing compiled
    // in: see `artm_provider::vendor`'s header.
    let catalogue = catalogue(cfg)?;
    let vendor = match cfg.vendor.as_deref() {
        None => None,
        Some(name) => Some(
            catalogue
                .find(name)
                .ok_or_else(|| {
                    artm_core::Error::Config(format!(
                        "provider.vendor = {name:?} is not a vendor artm knows: expected one of \
                         {}. Any other endpoint is one [[provider.vendors]] entry away — an id, \
                         a base_url and the name of the variable its key is in — or set \
                         provider.kind = \"openai-compatible\" and provider.base_url.",
                        catalogue.ids().join(", ")
                    ))
                })?
                .clone(),
        ),
    };
    let vendor = vendor.as_ref();

    // The wire. An explicit `kind` wins, and a vendor is only consulted when
    // the kind is still the default -- otherwise naming a vendor would
    // silently override a kind the user wrote down.
    let wire = match (cfg.kind, vendor) {
        (ProviderKind::OpenAiCompatible, _) => artm_provider::Wire::OpenAi,
        (ProviderKind::Anthropic, Some(v)) => v.wire,
        (ProviderKind::Anthropic, None) => artm_provider::Wire::Anthropic,
        (ProviderKind::Mock, _) => {
            return Err(artm_core::Error::Config(cfg.kind.why_unimplemented().to_owned()));
        }
    };

    let base_url = match (&cfg.base_url, vendor) {
        (Some(url), _) => url.clone(),
        (None, Some(v)) if !v.base_url.is_empty() => v.base_url.to_owned(),
        (None, Some(v)) => {
            return Err(artm_core::Error::Config(format!(
                "provider.vendor = {:?} has no shared endpoint, so provider.base_url is \
                 required: {}",
                v.id, v.note
            )));
        }
        (None, None) => match wire {
            artm_provider::Wire::Anthropic => AnthropicConfig::default().base_url,
            artm_provider::Wire::OpenAi => {
                return Err(artm_core::Error::Config(
                    "provider.kind = \"openai-compatible\" needs provider.base_url or \
                     provider.vendor: there is no default endpoint, and guessing one would \
                     send this conversation somewhere nobody chose."
                        .to_owned(),
                ));
            }
        },
    };

    // The model id is checked against Anthropic's published set only when the
    // Anthropic wire is in use. Elsewhere artm is not the authority on the
    // vendor's catalogue and must not refuse an id it merely has not heard of.
    let model = match wire {
        artm_provider::Wire::Anthropic => artm_provider::Model::anthropic_checked(&cfg.model)?,
        artm_provider::Wire::OpenAi => artm_provider::Model::new(&cfg.model)?,
    };

    // The credential, in three steps, and the precedence is the same one every
    // other field here follows: what the user wrote beats what is implied.
    //
    // 1. A source written in the configuration is always used.
    // 2. Otherwise the vendor's own variable, if it is set in this environment.
    // 3. Otherwise a credential artm wrote itself, if one exists for this
    //    vendor.
    //
    // Step 3 is the half that makes `/key save` worth having: a key the
    // interface accepted and wrote down has to still be there after a restart,
    // or the command is a way to retype a secret every morning. It is not
    // magic -- the file is one documented path per vendor under the user's own
    // config directory, mode 0600, written by nothing but that command -- and
    // it is reached only when the configuration said nothing and the
    // environment held nothing, so it can never shadow either.
    let default = artm_config::CredentialSource::default();
    let configured = cfg.credential != default;
    let credential = if configured {
        Some(cfg.credential.clone())
    } else {
        let from_env = vendor
            .and_then(|v| v.env_vars.first())
            .map(|var| artm_config::CredentialSource::Env { var: var.clone() });
        let is_set = |source: &artm_config::CredentialSource| match source {
            artm_config::CredentialSource::Env { var } => {
                std::env::var(var).is_ok_and(|v| !v.trim().is_empty())
            }
            _ => true,
        };
        let saved = paths
            .zip(vendor)
            .map(|(p, v)| p.credential_file(&v.id))
            .filter(|path| path.exists())
            .map(|path| artm_config::CredentialSource::File { path });

        match from_env {
            Some(env) if is_set(&env) => Some(env),
            // Step 4, which is the one that says *no*. A keyless vendor with
            // nothing configured, nothing in the environment and nothing saved
            // has no credential, and must not inherit the global default: that
            // default is `ANTHROPIC_API_KEY`, and handing it to the `base_url`
            // two fields up would send an Anthropic key to whatever is
            // listening on a local port. A key the user did save under the
            // vendor still wins -- they wrote it down for this endpoint.
            other => match saved {
                Some(file) => Some(file),
                None if !vendor.is_none_or(|v| v.needs_key) => None,
                None => Some(other.unwrap_or_else(|| cfg.credential.clone())),
            },
        }
    };

    Ok(ResolvedProvider { wire, base_url, model, credential, vendor: vendor.cloned() })
}

/// Build the provider a configuration asks for.
///
/// The one place that chooses a backend. `artmd` and `artm-agent` both call it,
/// because a daemon and a bare agent picking their provider by different routes
/// is how the two start disagreeing about what a configuration means.
/// `credential` is an `Option` because a local server is a vendor too. Ollama
/// and llama.cpp are in the catalogue with `needs_key = false`, and a turn
/// against one is not waiting on anything — so the alternative to this
/// `Option` was inventing a value to satisfy a parameter, which is how a
/// placeholder ends up in an `Authorization` header. The Anthropic wire has no
/// such case and says so by name rather than by sending an empty key and
/// reading the 401.
pub fn build_provider(
    cfg: &ProviderConfig,
    credential: Option<artm_provider::Credential>,
    seed: u64,
) -> artm_core::Result<Box<dyn artm_provider::Provider>> {
    let resolved = resolve_provider(cfg)?;
    match resolved.wire {
        artm_provider::Wire::Anthropic => {
            let credential = credential.ok_or_else(|| {
                artm_core::Error::Missing(
                    "the Anthropic API needs a credential and this run has none".to_owned(),
                )
            })?;
            let mut config = anthropic_config(cfg)?;
            config.base_url = resolved.base_url;
            config.model = resolved.model;
            Ok(Box::new(artm_provider::AnthropicProvider::new(config, credential, seed)?))
        }
        artm_provider::Wire::OpenAi => {
            let config = openai_config(cfg, &resolved)?;
            Ok(Box::new(artm_provider::OpenAiProvider::new(config, credential, seed)?))
        }
    }
}

/// Whether a turn against this configuration is waiting on a credential.
///
/// `false` only for a vendor the catalogue marks as needing none — a local
/// server. Everything else, including a configuration that names no vendor at
/// all, is treated as needing one: artm does not know what an unnamed endpoint
/// wants, and guessing "none" there would turn a missing key into a 401 whose
/// message does not mention that the key was never sent.
#[must_use]
pub fn needs_a_credential(cfg: &ProviderConfig) -> bool {
    // A catalogue that cannot be built is a configuration that cannot name a
    // keyless vendor either, so the conservative answer is the right one: a
    // turn is waiting on a credential until something says otherwise.
    catalogue(cfg).ok().is_none_or(|c| {
        cfg.vendor.as_deref().and_then(|id| c.find(id).cloned()).is_none_or(|v| v.needs_key)
    })
}

/// Where one vendor's key would come from, without building a provider.
///
/// `resolve_provider_in` answers this for the vendor a *configuration* names,
/// as one part of resolving an endpoint. This answers it for any vendor in the
/// catalogue, which is what something asking every vendor a question needs —
/// `/model list` asks each one what it serves, and a vendor whose key is not on
/// this machine is one it must not send an unauthenticated request for.
///
/// The precedence is the same as the resolver's, minus the step that cannot
/// apply: the vendor's own variable if it is set, then a credential artm wrote
/// itself under that vendor's id. A configured `provider.credential` is **not**
/// consulted, because it belongs to the vendor the configuration names and
/// handing it to another one is exactly how an Anthropic key ends up in a
/// request to somebody else's endpoint.
///
/// `None` means nothing would be sent: either the vendor wants no key, or there
/// is no key to send. The caller tells those apart with `vendor.needs_key`.
#[must_use]
pub fn vendor_credential(
    vendor: &artm_provider::Vendor,
    paths: Option<&artm_config::Paths>,
) -> Option<artm_config::CredentialSource> {
    if !vendor.needs_key {
        return None;
    }
    if let Some(var) = vendor.resolved_from() {
        return Some(artm_config::CredentialSource::Env { var: var.to_owned() });
    }
    paths
        .map(|p| p.credential_file(&vendor.id))
        .filter(|path| path.exists())
        .map(|path| artm_config::CredentialSource::File { path })
}

/// The note a `[[provider.vendors]]` entry is listed with when it wrote none.
///
/// Public so that something turning a listed vendor back into an entry -- the
/// interface's `/vendor set` -- can tell this apart from a note the user wrote,
/// and does not write the placeholder down as though they had.
pub const OWN_ENDPOINT_NOTE: &str = "your own endpoint, from provider.vendors";

/// The vendors this configuration can name: artm's table plus the user's own.
///
/// `[[provider.vendors]]` is turned into `artm_provider::Vendor` values here
/// because this crate is the one that depends on both halves — `artm-config`
/// does not know what a `Wire` is and `artm-provider` does not know what a
/// configuration layer is, which is the same separation the mirrored
/// `artm-shell` types exist for. A bad entry is a configuration error naming
/// the entry, not a vendor quietly missing from the list.
pub fn catalogue(cfg: &ProviderConfig) -> artm_core::Result<artm_provider::Catalogue> {
    let mut extra = Vec::with_capacity(cfg.vendors.len());
    for entry in &cfg.vendors {
        let wire = artm_provider::Wire::parse(&entry.wire).ok_or_else(|| {
            artm_core::Error::Config(format!(
                "provider.vendors {:?}: wire = {:?} is not a shape artm speaks. It speaks {}.",
                entry.id,
                entry.wire,
                artm_provider::Wire::spellings()
            ))
        })?;
        let mut vendor =
            artm_provider::Vendor::config(entry.id.trim(), entry.base_url.trim(), wire)
                .with_env(entry.env_vars().map(ToOwned::to_owned));
        // `needs_key` is the entry's answer when it gave one, and `with_env`'s
        // otherwise: naming a variable is what says a key is needed, and
        // `needs_key = true` with no variable is how a key typed at `/key save`
        // is declared.
        vendor.needs_key = entry.wants_key();
        if let Some(end) = entry.stream_end.as_deref() {
            vendor.stream_end = artm_provider::StreamEnd::parse(end).ok_or_else(|| {
                artm_core::Error::Config(format!(
                    "provider.vendors {:?}: stream_end = {end:?} is not one artm knows. It \
                     takes {}.",
                    entry.id,
                    artm_provider::StreamEnd::spellings()
                ))
            })?;
        }
        if let Some(label) = entry.label.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
            vendor.label = label.to_owned();
        }
        if let Some(example) = entry.example_model.as_deref().map(str::trim) {
            vendor.example_model = example.to_owned();
        }
        vendor.note = match entry.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(note) => note.to_owned(),
            // Not left empty: the note is the column that says what is
            // distinctive about an entry, and for one of the user's own the
            // most useful thing it can say is that it is theirs.
            None => OWN_ENDPOINT_NOTE.to_owned(),
        };
        extra.push(vendor);
    }
    artm_provider::Catalogue::with_config(extra).map_err(artm_core::Error::Config)
}

/// `ProviderConfig` -> `OpenAiConfig`.
pub fn openai_config(
    cfg: &ProviderConfig,
    resolved: &ResolvedProvider,
) -> artm_core::Result<artm_provider::OpenAiConfig> {
    let mut out = artm_provider::OpenAiConfig {
        model: resolved.model,
        effort: Some(effort(cfg)),
        max_tokens: cfg.max_tokens,
        retry: retry_policy(&cfg.retry),
        base_url: resolved.base_url.clone(),
        // `reasoning_effort` is sent only to vendors known to take it. An
        // unknown endpoint gets nothing, because a parameter a server does not
        // recognise is a 400 on the strict implementations and silently
        // ignored on the lenient ones, and artm cannot tell which it has.
        send_effort: matches!(
            resolved.vendor.as_ref().map(|v| v.id.as_str()),
            Some("openai" | "xai" | "deepseek" | "openrouter")
        ),
        stream_end: resolved.vendor.as_ref().map(|v| v.stream_end).unwrap_or_default(),
        ..artm_provider::OpenAiConfig::default()
    };
    out.inactivity_timeout = cfg.retry.request_timeout.to_duration();
    out.connect_timeout = out.connect_timeout.min(out.inactivity_timeout);
    out.validate().map_err(artm_core::Error::Config)?;
    Ok(out)
}

pub fn anthropic_config(cfg: &ProviderConfig) -> artm_core::Result<AnthropicConfig> {
    // Checked rather than merely parsed: on this wire a `claude-*` id artm does
    // not recognise is a typo, and the API answers one with a 404 that does not
    // say the id was wrong. See `Model::anthropic_checked`.
    let model: Model = Model::anthropic_checked(&cfg.model)?;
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
        let cfg =
            LeaseConfig { idle_release: artm_config::Millis::NEVER, ..LeaseConfig::default() };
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

    // ---- provider resolution ----
    //
    // Three settings that have to agree, so the tests are about precedence
    // rather than about any one field.

    fn provider() -> ProviderConfig {
        ProviderConfig::default()
    }

    /// A local server is a vendor too, and nothing about it is waiting on a
    /// key. The catalogue says so; this is the question the launcher asks of
    /// it, and the answer is what keeps the agent from opening a credential
    /// prompt for an endpoint that would reject what was typed into it.
    #[test]
    fn only_a_vendor_that_wants_no_key_needs_no_credential() {
        let mut cfg = provider();
        assert!(needs_a_credential(&cfg), "an unnamed endpoint is assumed to want one");

        cfg.vendor = Some("ollama".into());
        cfg.kind = artm_config::schema::ProviderKind::OpenAiCompatible;
        assert!(!needs_a_credential(&cfg));

        cfg.vendor = Some("groq".into());
        assert!(needs_a_credential(&cfg));

        // A vendor nothing in the catalogue matches is not a licence to send a
        // turn with no credential: `resolve_provider_in` refuses the name
        // outright, and this must not be the one place that waves it through.
        cfg.vendor = Some("nope".into());
        assert!(needs_a_credential(&cfg));
    }

    /// And the wire that cannot do without one says so by name.
    #[test]
    fn the_anthropic_wire_refuses_to_be_built_without_a_credential() {
        let e = match build_provider(&provider(), None, 0) {
            Err(e) => e,
            // Spelled out rather than `expect_err`, which wants a `Debug` the
            // boxed provider does not have and must not be given: a provider
            // that printed itself would print its credential.
            Ok(_) => panic!("the Anthropic wire must not be built without a credential"),
        };
        assert!(e.is_missing(), "{e:?}");
        assert!(format!("{e}").contains("credential"), "{e}");

        // The OpenAI wire takes the same `None` and builds, because a local
        // server is reached without one.
        let cfg = ProviderConfig {
            kind: artm_config::schema::ProviderKind::OpenAiCompatible,
            vendor: Some("ollama".into()),
            model: "qwen3:32b".into(),
            ..provider()
        };
        assert!(build_provider(&cfg, None, 0).is_ok(), "a keyless local server must be reachable");
    }

    /// The configuration everybody had before any of this existed still means
    /// exactly what it meant.
    #[test]
    fn a_configuration_with_no_vendor_is_anthropic_as_before() {
        let r = resolve_provider(&provider()).expect("resolved");
        assert_eq!(r.wire, artm_provider::Wire::Anthropic);
        assert_eq!(r.model, artm_provider::Model::Opus55);
        assert!(r.base_url.contains("api.anthropic.com"));
        assert_eq!(
            r.credential,
            Some(artm_config::CredentialSource::Env { var: "ANTHROPIC_API_KEY".into() })
        );
        assert!(r.vendor.is_none());
    }

    /// One word configures a vendor: the wire, the endpoint and the credential
    /// variable all come from the catalogue.
    #[test]
    fn naming_a_vendor_supplies_the_wire_the_endpoint_and_the_variable() {
        let cfg = ProviderConfig {
            vendor: Some("groq".into()),
            model: "llama-3.3-70b-versatile".into(),
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(r.wire, artm_provider::Wire::OpenAi);
        assert_eq!(r.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(
            r.credential,
            Some(artm_config::CredentialSource::Env { var: "GROQ_API_KEY".into() })
        );
        assert_eq!(r.model.id(), "llama-3.3-70b-versatile");
    }

    fn declared(id: &str, base_url: &str) -> artm_config::schema::VendorEntry {
        artm_config::schema::VendorEntry {
            id: id.to_owned(),
            base_url: base_url.to_owned(),
            ..artm_config::schema::VendorEntry::default()
        }
    }

    /// **An endpoint artm has never heard of, reached by name.** The whole
    /// point of `[[provider.vendors]]`: the user's entry resolves to the same
    /// three things a built-in does — a wire, an endpoint and the variable its
    /// key is in.
    #[test]
    fn an_endpoint_the_user_declared_resolves_exactly_as_a_built_in_one_does() {
        let mut lumo = declared("lumo", "https://api.lumo.example/v1");
        lumo.api_key_env = Some("LUMO_API_KEY".to_owned());
        let cfg = ProviderConfig {
            vendor: Some("lumo".into()),
            model: "lumo-1-large".into(),
            vendors: vec![lumo],
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(r.wire, artm_provider::Wire::OpenAi);
        assert_eq!(r.base_url, "https://api.lumo.example/v1");
        assert_eq!(
            r.credential,
            Some(artm_config::CredentialSource::Env { var: "LUMO_API_KEY".into() })
        );
        assert_eq!(r.model.id(), "lumo-1-large", "and the id is the user's, unchecked");
        assert_eq!(r.vendor.as_ref().map(|v| v.id.as_str()), Some("lumo"));
        assert!(needs_a_credential(&cfg), "it named a variable, so it wants a key");
    }

    /// A declared endpoint with no variable is a local server: nothing is
    /// waiting on a key, and the global default must not be handed to it. That
    /// default is `ANTHROPIC_API_KEY`, and sending it to somebody's gateway is
    /// the failure `ResolvedProvider::credential`'s `Option` exists for.
    #[test]
    fn a_declared_endpoint_with_no_variable_is_sent_no_credential_at_all() {
        let cfg = ProviderConfig {
            vendor: Some("work-gw".into()),
            model: "local".into(),
            vendors: vec![declared("work-gw", "http://10.0.0.4:8080")],
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(r.credential, None, "no key is a resolution, not an absence of one");
        assert!(!needs_a_credential(&cfg));
    }

    /// `stream_end` reaches the OpenAI reader, and a misspelling is a
    /// configuration error naming the entry.
    #[test]
    fn a_declared_stream_end_reaches_the_openai_config() {
        let mut gw = declared("work-gw", "http://10.0.0.4:8080");
        gw.stream_end = Some("finish".to_owned());
        let cfg = ProviderConfig {
            vendor: Some("work-gw".into()),
            model: "local".into(),
            vendors: vec![gw],
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(
            openai_config(&cfg, &r).expect("config").stream_end,
            artm_provider::StreamEnd::FinishReason
        );

        let plain =
            ProviderConfig { vendor: Some("openai".into()), model: "gpt-5".into(), ..provider() };
        let r = resolve_provider(&plain).expect("resolved");
        assert_eq!(
            openai_config(&plain, &r).expect("config").stream_end,
            artm_provider::StreamEnd::Done,
            "built-ins wait for [DONE]"
        );

        let mut bad = declared("work-gw", "http://10.0.0.4:8080");
        bad.stream_end = Some("eventually".to_owned());
        let err = catalogue(&ProviderConfig { vendors: vec![bad], ..provider() })
            .expect_err("not a stream end");
        assert!(err.to_string().contains("work-gw"), "{err}");
    }

    /// Declaring a built-in's id points that word at your own endpoint, rather
    /// than adding a second answer to it.
    #[test]
    fn a_declared_endpoint_may_stand_in_for_a_built_in_vendor() {
        let mut gw = declared("openai", "http://localhost:9000/v1");
        gw.api_key_env = Some("GATEWAY_KEY".to_owned());
        let cfg = ProviderConfig {
            vendor: Some("openai".into()),
            model: "gpt-5".into(),
            vendors: vec![gw],
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(r.base_url, "http://localhost:9000/v1");
        assert_eq!(
            r.credential,
            Some(artm_config::CredentialSource::Env { var: "GATEWAY_KEY".into() })
        );
        assert_eq!(
            catalogue(&cfg).expect("a catalogue").len(),
            artm_provider::Catalogue::builtin().len()
        );
    }

    /// An entry artm's backend could not reach is a configuration error naming
    /// the entry, not a vendor quietly missing from the list.
    #[test]
    fn an_unreachable_declared_endpoint_is_refused_by_name() {
        let cfg = ProviderConfig {
            vendor: Some("lumo".into()),
            vendors: vec![declared("lumo", "api.lumo.example/v1")],
            ..provider()
        };
        let e = resolve_provider(&cfg).expect_err("not an http endpoint");
        assert!(e.to_string().contains("lumo"), "{e}");
    }

    /// Which key one vendor would use, asked of a vendor the configuration does
    /// not name — what `/model list` needs, and the step it must not take: a
    /// configured credential belongs to the vendor the configuration names, and
    /// handing it to another is how one vendor's key reaches another's endpoint.
    #[test]
    fn a_vendors_own_key_is_found_without_borrowing_the_configured_one() {
        let catalogue = artm_provider::Catalogue::builtin();
        let ollama = catalogue.find("ollama").expect("ollama");
        assert_eq!(vendor_credential(ollama, None), None, "a local server wants none");

        let anthropic = catalogue.find("anthropic").expect("anthropic");
        match vendor_credential(anthropic, None) {
            // Whether this machine has the variable set decides which it is,
            // and both answers are correct; what must never happen is a
            // credential from somewhere else.
            Some(artm_config::CredentialSource::Env { var }) => {
                assert_eq!(var, "ANTHROPIC_API_KEY");
            }
            None => {}
            other => panic!("no other source may be invented: {other:?}"),
        }
    }

    /// The precedence rule, in the field where getting it wrong is worst: a
    /// user who wrote an endpoint down must reach that endpoint.
    #[test]
    fn an_explicit_base_url_beats_the_vendors_own() {
        let cfg = ProviderConfig {
            vendor: Some("openai".into()),
            base_url: Some("http://localhost:8080/v1".into()),
            model: "local".into(),
            ..provider()
        };
        let r = resolve_provider(&cfg).expect("resolved");
        assert_eq!(r.base_url, "http://localhost:8080/v1");
    }

    /// And a credential the user wrote down is never replaced by a vendor's
    /// preferred variable.
    #[test]
    fn an_explicit_credential_beats_the_vendors_own() {
        let mine = artm_config::CredentialSource::File { path: "/home/u/.key".into() };
        let cfg = ProviderConfig {
            vendor: Some("groq".into()),
            credential: mine.clone(),
            model: "llama-3.3-70b-versatile".into(),
            ..provider()
        };
        assert_eq!(resolve_provider(&cfg).expect("resolved").credential, Some(mine));
    }

    /// The saved-credential fallback, and the precedence that keeps it from
    /// shadowing anything. A key artm wrote is reached only when the
    /// configuration said nothing and the environment held nothing.
    #[test]
    fn a_saved_credential_is_reached_last_and_shadows_nothing() {
        let root = std::env::temp_dir().join(format!(
            "artm-settings-cred-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
        ));
        let paths = artm_config::Paths::rooted(&root);
        let cfg = ProviderConfig {
            vendor: Some("groq".into()),
            model: "llama-3.3-70b-versatile".into(),
            ..provider()
        };

        // Nothing saved: the vendor's variable is named, whether or not it is
        // set, so the error a user gets still tells them what to export.
        let r = resolve_provider_in(&cfg, Some(&paths)).expect("resolved");
        assert_eq!(
            r.credential,
            Some(artm_config::CredentialSource::Env { var: "GROQ_API_KEY".into() }),
            "with nothing saved it is the vendor's variable"
        );

        // Saved, and the variable unset in this process: the file is used.
        let saved = paths.credential_file("groq");
        crate::credential::save(&saved, "sk-saved").expect("saved");
        if std::env::var("GROQ_API_KEY").is_err() {
            let r = resolve_provider_in(&cfg, Some(&paths)).expect("resolved");
            assert_eq!(
                r.credential,
                Some(artm_config::CredentialSource::File { path: saved.clone() }),
                "a saved key is used when the environment has none"
            );
        }

        // A credential written in the configuration always wins.
        let mine = artm_config::CredentialSource::File { path: "/home/u/.key".into() };
        let explicit = ProviderConfig { credential: mine.clone(), ..cfg.clone() };
        assert_eq!(
            resolve_provider_in(&explicit, Some(&paths)).expect("resolved").credential,
            Some(mine),
            "what the user wrote beats what artm saved"
        );

        // And a caller that did not ask about saved credentials never sees one.
        assert_eq!(
            resolve_provider(&cfg).expect("resolved").credential,
            Some(artm_config::CredentialSource::Env { var: "GROQ_API_KEY".into() }),
            "the plain form answers from the file and the environment alone"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The fallback that must *not* happen: a local server never inherits the
    /// global default credential.
    ///
    /// `CredentialSource::default()` is `ANTHROPIC_API_KEY`, so before the
    /// resolution could answer "none" at all, `/vendor ollama` on a machine
    /// with that variable set resolved to it -- and the next turn put a real
    /// Anthropic key in an `Authorization` header bound for `localhost:11434`,
    /// reachable by any process on the box.
    #[test]
    fn a_keyless_vendor_resolves_to_no_credential_and_never_the_default() {
        for id in ["ollama", "llama-cpp"] {
            let cfg = ProviderConfig {
                kind: artm_config::schema::ProviderKind::OpenAiCompatible,
                vendor: Some(id.into()),
                model: "qwen3:32b".into(),
                ..provider()
            };
            let r = resolve_provider(&cfg).expect("resolved");
            assert_eq!(r.credential, None, "{id} wants no credential and must be given none");
            assert!(r.base_url.starts_with("http://localhost"), "{}", r.base_url);
        }
    }

    /// The other half of it: a key the user saved *for* the local server is
    /// still theirs to have, because they wrote it down for this endpoint.
    #[test]
    fn a_keyless_vendor_still_uses_a_credential_that_was_saved_for_it() {
        let root = std::env::temp_dir().join(format!(
            "artm-settings-keyless-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let paths = artm_config::Paths::rooted(&root);
        let cfg = ProviderConfig {
            kind: artm_config::schema::ProviderKind::OpenAiCompatible,
            vendor: Some("ollama".into()),
            model: "qwen3:32b".into(),
            ..provider()
        };
        assert_eq!(
            resolve_provider_in(&cfg, Some(&paths)).expect("resolved").credential,
            None,
            "nothing saved, nothing resolved"
        );

        let saved = paths.credential_file("ollama");
        crate::credential::save(&saved, "sk-local").expect("saved");
        assert_eq!(
            resolve_provider_in(&cfg, Some(&paths)).expect("resolved").credential,
            Some(artm_config::CredentialSource::File { path: saved }),
            "a key saved for this vendor is used"
        );

        // And one written in the configuration, which beats everything.
        let mine = artm_config::CredentialSource::File { path: "/home/u/.key".into() };
        let explicit = ProviderConfig { credential: mine.clone(), ..cfg };
        assert_eq!(
            resolve_provider_in(&explicit, Some(&paths)).expect("resolved").credential,
            Some(mine)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The one vendor with no shared endpoint has to say so rather than be
    /// given a plausible wrong one.
    #[test]
    fn a_vendor_with_no_shared_endpoint_requires_a_base_url() {
        let cfg = ProviderConfig { vendor: Some("azure".into()), ..provider() };
        let e = resolve_provider(&cfg).expect_err("azure has no shared endpoint");
        assert!(e.to_string().contains("base_url"), "{e}");
    }

    /// An OpenAI-compatible kind with nothing to point at must refuse rather
    /// than default to somebody's endpoint.
    #[test]
    fn the_openai_kind_refuses_to_guess_an_endpoint() {
        let cfg = ProviderConfig {
            kind: artm_config::schema::ProviderKind::OpenAiCompatible,
            ..provider()
        };
        let e = resolve_provider(&cfg).expect_err("there is no default endpoint");
        assert!(e.to_string().contains("base_url"), "{e}");
        assert!(e.to_string().contains("nobody chose"), "it must say why: {e}");
    }

    #[test]
    fn an_unknown_vendor_names_the_ones_that_exist_and_the_way_round_it() {
        let cfg = ProviderConfig { vendor: Some("nope".into()), ..provider() };
        let e = resolve_provider(&cfg).expect_err("unknown");
        let msg = e.to_string();
        assert!(msg.contains("groq"), "{msg}");
        assert!(msg.contains("openai-compatible"), "a vendor not listed is still usable: {msg}");
    }

    /// The near-miss check is scoped to the wire where it is true. A typo'd
    /// Claude id is refused; another vendor's id is artm's business to carry,
    /// not to validate.
    #[test]
    fn a_model_id_is_checked_on_the_anthropic_wire_and_carried_on_the_other() {
        let typo = ProviderConfig { model: "claude-opus-5.5".into(), ..provider() };
        assert!(resolve_provider(&typo).is_err(), "a near-miss claude id is a typo");

        let other = ProviderConfig {
            vendor: Some("deepseek".into()),
            model: "deepseek-reasoner".into(),
            ..provider()
        };
        let r = resolve_provider(&other).expect("another vendor's id is not artm's to judge");
        assert_eq!(r.model.id(), "deepseek-reasoner");
        assert!(!r.model.is_known());
    }

    /// `reasoning_effort` goes only to endpoints known to take it, because a
    /// parameter a strict server does not recognise is a 400.
    #[test]
    fn the_effort_knob_is_sent_only_where_it_is_known_to_be_understood() {
        let on =
            ProviderConfig { vendor: Some("openai".into()), model: "gpt-5".into(), ..provider() };
        let r = resolve_provider(&on).expect("resolved");
        assert!(openai_config(&on, &r).expect("config").send_effort);

        let off = ProviderConfig {
            vendor: Some("ollama".into()),
            model: "qwen3:32b".into(),
            ..provider()
        };
        let r = resolve_provider(&off).expect("resolved");
        assert!(!openai_config(&off, &r).expect("config").send_effort);
    }

    /// `mock` is still refused, and the message says what to use instead.
    #[test]
    fn the_mock_kind_is_still_not_reachable_from_a_configuration() {
        let cfg = ProviderConfig { kind: artm_config::schema::ProviderKind::Mock, ..provider() };
        let e = resolve_provider(&cfg).expect_err("mock is not configurable");
        assert!(e.to_string().contains("--no-runs"), "{e}");
    }
}
