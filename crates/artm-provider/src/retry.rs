//! When to try again, and when trying again is just spending money twice.
//!
//! Retry logic is where naive HTTP clients go wrong in both directions at once:
//! they retry a 400 forever and give up on a 529 immediately. So this module is
//! shaped like the rest of artm's destructive-decision code — a set of numbered
//! rules and a **pure function** of the observed failure, with no clock, no
//! sleeping and no I/O. [`classify`] is the whole policy, and every rule in it
//! is a test name.
//!
//! The rules:
//!
//! 1. **429 is retryable, honouring `retry-after`** — except a spend-cap 429,
//!    which has no `retry-after` and carries
//!    `error.details.error_code: "enforced_spend_limit_reached"`. Retrying that
//!    one cannot succeed until a human raises a limit, so artm refuses and says
//!    so.
//! 2. **500, 502, 503 and 529 are retryable** with exponential backoff. 529 is
//!    `overloaded_error` and is the one a busy afternoon actually produces.
//! 3. **A timeout or a transport error is retryable.** This one is a judgement
//!    call and worth stating plainly: a Messages request is not idempotent in
//!    billing terms, so a request that was received but whose response was lost
//!    gets paid for twice. artm retries anyway, because a lost turn in the
//!    middle of a long agent run costs far more than one duplicated call.
//! 4. **A truncated stream is retryable.** The stream ended without
//!    `message_stop`; there is no usable turn and no way to resume one.
//! 5. **400, 401, 402, 403, 404 and 413 are never retried.** These say artm or
//!    the organisation is misconfigured, and a retry loop around them turns a
//!    clear error into a slow one. They do not even become a refusal: they come
//!    back as [`artm_core::Error`], because the run should stop rather than
//!    record a failed turn and carry on.
//! 6. **Malformed tool-use JSON is retried once.** It is a model-side flake and
//!    a second sample usually parses. Twice would be superstition.
//! 7. **A truncated turn (`max_tokens`) is not retried at all.** The same
//!    request would spend the same budget to be cut off in the same place.
//!    Raising the ceiling is a decision for a human or for the run loop, not a
//!    reflex.
//! 8. **Attempts are capped.** When the cap is reached the failure becomes a
//!    [`crate::decision::Refusal`] naming how many attempts were made.
//!
//! Backoff is exponential with full jitter, and the jitter comes from a
//! deterministic hash rather than a random number generator. That is not
//! squeamishness about a dependency: it means the backoff schedule is a pure
//! function of `(attempt, seed)` and can be *tested* — that the spread is real,
//! that the ceiling holds, that two concurrent runs with different seeds do not
//! march in lockstep. Six agents hitting the same rate limit and then retrying
//! at the same instant is the thundering herd this exists to break up.

use std::time::Duration;

use artm_core::Error;

use crate::decision::{Refusal, RefusalKind};
use crate::usage::Usage;

/// A call that failed, and what the service had billed for it by then.
///
/// Distinct from [`WireFailure`] because the rails decide on the failure alone,
/// while the ledger needs the other half: a stream that dies after
/// `message_start` has already been charged for its whole prompt, and a call
/// recorded as costing nothing is how a run that fails over and over comes in
/// under its own token ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallFailure {
    /// Boxed so the `Err` side of every call stays small.
    pub(crate) failure: Box<WireFailure>,
    /// Zero when nothing was reported before the failure.
    pub(crate) billed: Usage,
}

impl CallFailure {
    pub(crate) fn new(failure: WireFailure, billed: Usage) -> Self {
        Self { failure: Box::new(failure), billed }
    }
}

impl From<WireFailure> for CallFailure {
    /// A failure before the service reported any usage.
    fn from(failure: WireFailure) -> Self {
        Self::new(failure, Usage::default())
    }
}

/// What came back instead of a usable turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFailure {
    /// A non-2xx response.
    Status {
        code: u16,
        /// `error.type`, e.g. `rate_limit_error`, `overloaded_error`.
        kind: Option<String>,
        /// `error.details.error_code`, which is where a spend-cap 429 identifies
        /// itself.
        error_code: Option<String>,
        /// The `retry-after` header, in seconds, if present.
        retry_after: Option<Duration>,
        /// `error.message`, for the log and for the user.
        message: String,
    },
    /// The connection failed, or TLS did, or DNS did. No response at all.
    Transport(String),
    /// No bytes for longer than the inactivity deadline.
    Timeout { after: Duration },
    /// The SSE stream ended without a `message_stop` event.
    TruncatedStream { events: usize },
    /// A tool call whose input was not valid JSON, or not the shape the schema
    /// promises.
    MalformedToolUse { tool: String, detail: String },
    /// The turn hit `max_tokens`.
    Truncated { max_tokens: u32 },
}

impl WireFailure {
    /// A sentence for the human and for the model.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Status { code, kind, message, .. } => {
                let kind = kind.as_deref().unwrap_or("error");
                format!("HTTP {code} {kind}: {message}")
            }
            Self::Transport(e) => format!("could not reach the provider: {e}"),
            Self::Timeout { after } => {
                format!("no bytes from the provider for {}s", after.as_secs())
            }
            Self::TruncatedStream { events } => {
                format!("the response stream ended after {events} event(s) with no message_stop")
            }
            Self::MalformedToolUse { tool, detail } => {
                format!("the {tool} call's input was not usable: {detail}")
            }
            Self::Truncated { max_tokens } => {
                format!(
                    "the turn was cut off at max_tokens = {max_tokens}, so any command in it \
                     may be incomplete"
                )
            }
        }
    }

    /// True for the statuses that mean artm, or the organisation, is
    /// misconfigured. Rule 5.
    #[must_use]
    pub const fn is_configuration_fault(&self) -> bool {
        match self {
            Self::Status { code, .. } => {
                matches!(code, 400 | 401 | 402 | 403 | 404 | 413 | 422)
            }
            _ => false,
        }
    }

    /// The `artm_core::Error` a configuration fault becomes.
    ///
    /// Mapped by meaning rather than by number so a caller can match on
    /// something useful: a bad model id is `NotFound`, a missing key is
    /// `Config`, an over-size request is `Capacity`.
    #[must_use]
    pub fn into_error(self) -> Error {
        match self {
            Self::Status { code, message, .. } => match code {
                400 | 422 => {
                    Error::Protocol(format!("the provider rejected the request: {message}"))
                }
                401 => Error::Config(format!(
                    "the provider rejected the credential: {message}. Set ANTHROPIC_API_KEY, \
                     or ANTHROPIC_AUTH_TOKEN for an OAuth token."
                )),
                402 => Error::Refused(format!("billing: {message}")),
                403 => Error::Refused(format!("this credential may not do that: {message}")),
                404 => Error::NotFound(format!(
                    "{message} (a model id that does not exist and one this organisation \
                     cannot use look identical here)"
                )),
                413 => Error::Capacity(format!("the request is too large: {message}")),
                other => Error::Protocol(format!("HTTP {other}: {message}")),
            },
            other => Error::Protocol(other.describe()),
        }
    }
}

/// How many times, and how long to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first. `1` means never retry.
    pub max_attempts: u32,
    /// The first backoff. Doubles each attempt, before jitter.
    pub base: Duration,
    /// Ceiling on a single wait, after doubling and before jitter.
    pub max_backoff: Duration,
    /// Cap on a server-supplied `retry-after`.
    ///
    /// A `retry-after` is honoured because the server knows its own limits, but
    /// not unboundedly: a header asking for twenty minutes should surface as a
    /// stalled run rather than a silent twenty-minute sleep inside a turn.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            // Four attempts: enough to ride out a transient 529, few enough
            // that a sustained outage reaches the user inside a minute.
            max_attempts: 4,
            base: Duration::from_millis(500),
            max_backoff: Duration::from_secs(16),
            max_retry_after: Duration::from_secs(60),
        }
    }
}

impl RetryPolicy {
    /// Never retry. For a test, or for a caller that wants to decide itself.
    #[must_use]
    pub const fn once() -> Self {
        Self {
            max_attempts: 1,
            base: Duration::ZERO,
            max_backoff: Duration::ZERO,
            max_retry_after: Duration::ZERO,
        }
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.max_attempts == 0 {
            return Err("provider.max_attempts = 0 would never issue a request".into());
        }
        if self.base > self.max_backoff {
            return Err(format!(
                "provider.base backoff ({:?}) exceeds max_backoff ({:?})",
                self.base, self.max_backoff
            ));
        }
        Ok(())
    }
}

/// What to do about a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// Wait, then issue the request again.
    Retry { after: Duration },
    /// Stop, and report this as a failed turn with a reason.
    GiveUp(Refusal),
    /// Stop the run: artm or the organisation is misconfigured.
    Fatal(String),
}

/// The policy. A pure function of the failure, the attempt number and a seed.
///
/// `attempt` is 1-based: the first failure is attempt 1. `seed` is any value
/// that differs between concurrent runs — a run id works, and so does a request
/// id — and only perturbs the jitter.
#[must_use]
pub fn classify(failure: &WireFailure, attempt: u32, policy: RetryPolicy, seed: u64) -> Attempt {
    // Rule 5, first: a configuration fault must not be retried and must not be
    // softened into a failed turn either.
    if failure.is_configuration_fault() {
        return Attempt::Fatal(failure.describe());
    }

    let retryable_after = match failure {
        // Rule 1.
        WireFailure::Status { code: 429, error_code, retry_after, .. } => {
            if error_code.as_deref() == Some("enforced_spend_limit_reached") {
                return Attempt::GiveUp(Refusal::permanent(
                    RefusalKind::SpendCapReached,
                    "the organisation's spend limit is reached; retrying cannot clear it",
                ));
            }
            Some(retry_after.map(|d| d.min(policy.max_retry_after)))
        }
        // Rule 2.
        WireFailure::Status { code: 500 | 502 | 503 | 529, retry_after, .. } => {
            Some(retry_after.map(|d| d.min(policy.max_retry_after)))
        }
        // An unexpected status that is not a known configuration fault. Treated
        // as retryable only if it is a 5xx; anything else is reported.
        WireFailure::Status { code, .. } if *code >= 500 => Some(None),
        WireFailure::Status { .. } => {
            return Attempt::GiveUp(Refusal::permanent(
                RefusalKind::Transport { attempts: attempt },
                failure.describe(),
            ));
        }
        // Rules 3 and 4.
        WireFailure::Transport(_) | WireFailure::Timeout { .. } => Some(None),
        WireFailure::TruncatedStream { .. } => Some(None),
        // Rule 6: once, and only once.
        WireFailure::MalformedToolUse { tool, detail } => {
            if attempt >= 2 {
                return Attempt::GiveUp(Refusal::permanent(
                    RefusalKind::MalformedToolUse { tool: tool.clone(), detail: detail.clone() },
                    failure.describe(),
                ));
            }
            Some(None)
        }
        // Rule 7.
        WireFailure::Truncated { max_tokens } => {
            return Attempt::GiveUp(Refusal::permanent(
                RefusalKind::OutputTruncated { max_tokens: *max_tokens },
                failure.describe(),
            ));
        }
    };

    // Rule 8.
    if attempt >= policy.max_attempts {
        return Attempt::GiveUp(Refusal::transient(
            RefusalKind::Transport { attempts: attempt },
            failure.describe(),
        ));
    }

    let after = retryable_after.flatten().unwrap_or_else(|| backoff(attempt, policy, seed));
    Attempt::Retry { after }
}

/// Exponential backoff with full jitter, deterministic in `seed`.
///
/// `base * 2^(attempt-1)`, clamped to `max_backoff`, then scaled by a fraction
/// in `[0.5, 1.0]` drawn from a hash of `(attempt, seed)`. Full jitter down to
/// zero would let a retry land immediately and defeat the point; half is the
/// usual compromise.
#[must_use]
pub fn backoff(attempt: u32, policy: RetryPolicy, seed: u64) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let grown = policy.base.saturating_mul(1u32 << shift);
    let capped = grown.min(policy.max_backoff);
    let millis = u64::try_from(capped.as_millis()).unwrap_or(u64::MAX);
    // 512..=1024 over 1024: half the window, inclusive of the full wait.
    let fraction = 512 + (mix(seed ^ u64::from(attempt)) % 513);
    Duration::from_millis(millis.saturating_mul(fraction) / 1024)
}

/// `splitmix64`'s finalizer. Enough avalanche to decorrelate two run ids that
/// differ by one, and three lines rather than a dependency.
const fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: u16) -> WireFailure {
        WireFailure::Status {
            code,
            kind: None,
            error_code: None,
            retry_after: None,
            message: "boom".into(),
        }
    }

    const SEED: u64 = 0x1234_5678;

    #[test]
    fn rate_limits_and_overloads_are_retried_with_backoff() {
        for code in [429, 500, 502, 503, 529] {
            let a = classify(&status(code), 1, RetryPolicy::default(), SEED);
            assert!(matches!(a, Attempt::Retry { .. }), "HTTP {code} -> {a:?}");
        }
    }

    #[test]
    fn a_server_supplied_retry_after_is_honoured_instead_of_the_backoff() {
        let f = WireFailure::Status {
            code: 429,
            kind: Some("rate_limit_error".into()),
            error_code: None,
            retry_after: Some(Duration::from_secs(7)),
            message: "slow down".into(),
        };
        assert_eq!(
            classify(&f, 1, RetryPolicy::default(), SEED),
            Attempt::Retry { after: Duration::from_secs(7) }
        );
    }

    #[test]
    fn an_absurd_retry_after_is_capped_rather_than_slept_through() {
        let f = WireFailure::Status {
            code: 529,
            kind: Some("overloaded_error".into()),
            error_code: None,
            retry_after: Some(Duration::from_secs(1_200)),
            message: "overloaded".into(),
        };
        let policy = RetryPolicy::default();
        assert_eq!(classify(&f, 1, policy, SEED), Attempt::Retry { after: policy.max_retry_after });
    }

    /// The one 429 that is not transient at all.
    #[test]
    fn a_spend_cap_rate_limit_is_refused_rather_than_retried() {
        let f = WireFailure::Status {
            code: 429,
            kind: Some("rate_limit_error".into()),
            error_code: Some("enforced_spend_limit_reached".into()),
            retry_after: None,
            message: "monthly spend cap reached".into(),
        };
        let Attempt::GiveUp(r) = classify(&f, 1, RetryPolicy::default(), SEED) else {
            panic!("a spend cap must not be retried");
        };
        assert!(!r.retryable);
        assert_eq!(r.kind, RefusalKind::SpendCapReached, "its own kind, so the floor can tell");
        assert!(r.reason.contains("spend limit"), "{}", r.reason);
    }

    #[test]
    fn a_misconfiguration_is_fatal_and_never_retried() {
        for code in [400, 401, 402, 403, 404, 413, 422] {
            let a = classify(&status(code), 1, RetryPolicy::default(), SEED);
            assert!(matches!(a, Attempt::Fatal(_)), "HTTP {code} -> {a:?}");
        }
    }

    #[test]
    fn a_bad_credential_names_the_environment_variables_to_set() {
        let e = WireFailure::Status {
            code: 401,
            kind: Some("authentication_error".into()),
            error_code: None,
            retry_after: None,
            message: "invalid x-api-key".into(),
        }
        .into_error();
        let msg = e.to_string();
        assert!(msg.contains("ANTHROPIC_API_KEY"), "{msg}");
        assert!(msg.contains("ANTHROPIC_AUTH_TOKEN"), "{msg}");
    }

    #[test]
    fn an_unusable_model_id_becomes_not_found_and_says_why_it_is_ambiguous() {
        let e = WireFailure::Status {
            code: 404,
            kind: Some("not_found_error".into()),
            error_code: None,
            retry_after: None,
            message: "model: claude-opus-9".into(),
        }
        .into_error();
        assert!(matches!(e, Error::NotFound(_)), "{e:?}");
        assert!(e.to_string().contains("cannot use"), "{e}");
    }

    #[test]
    fn a_transport_error_or_timeout_is_retried() {
        let policy = RetryPolicy::default();
        assert!(matches!(
            classify(&WireFailure::Transport("dns".into()), 1, policy, SEED),
            Attempt::Retry { .. }
        ));
        assert!(matches!(
            classify(&WireFailure::Timeout { after: Duration::from_secs(30) }, 1, policy, SEED),
            Attempt::Retry { .. }
        ));
    }

    #[test]
    fn a_truncated_stream_is_retried_because_there_is_no_partial_turn_to_keep() {
        assert!(matches!(
            classify(&WireFailure::TruncatedStream { events: 12 }, 1, RetryPolicy::default(), SEED),
            Attempt::Retry { .. }
        ));
    }

    #[test]
    fn malformed_tool_use_is_retried_exactly_once() {
        let f = WireFailure::MalformedToolUse {
            tool: "bash".into(),
            detail: "unterminated string".into(),
        };
        let policy = RetryPolicy::default();
        assert!(matches!(classify(&f, 1, policy, SEED), Attempt::Retry { .. }));
        let Attempt::GiveUp(r) = classify(&f, 2, policy, SEED) else {
            panic!("a second malformed sample is not a flake");
        };
        assert!(!r.retryable);
        assert!(matches!(r.kind, RefusalKind::MalformedToolUse { .. }));
    }

    /// Retrying a truncated turn spends the same budget to be cut off in the
    /// same place.
    #[test]
    fn a_turn_truncated_at_max_tokens_is_refused_rather_than_retried() {
        let f = WireFailure::Truncated { max_tokens: 32_000 };
        let Attempt::GiveUp(r) = classify(&f, 1, RetryPolicy::default(), SEED) else {
            panic!("must not retry a max_tokens truncation");
        };
        assert_eq!(r.kind, RefusalKind::OutputTruncated { max_tokens: 32_000 });
        assert!(r.reason.contains("incomplete"), "{}", r.reason);
    }

    #[test]
    fn the_attempt_cap_turns_a_retryable_failure_into_a_refusal_naming_the_count() {
        let policy = RetryPolicy { max_attempts: 3, ..RetryPolicy::default() };
        assert!(matches!(classify(&status(529), 2, policy, SEED), Attempt::Retry { .. }));
        let Attempt::GiveUp(r) = classify(&status(529), 3, policy, SEED) else {
            panic!("the cap must stop the loop");
        };
        assert_eq!(r.kind, RefusalKind::Transport { attempts: 3 });
        assert!(r.retryable, "the run loop may still choose to try later");
    }

    #[test]
    fn backoff_doubles_and_then_stops_at_the_ceiling() {
        let policy = RetryPolicy {
            base: Duration::from_millis(1_000),
            max_backoff: Duration::from_millis(4_000),
            ..RetryPolicy::default()
        };
        // Full-jitter floor is half the window, so compare against bounds.
        for (attempt, lo, hi) in
            [(1, 500, 1_000), (2, 1_000, 2_000), (3, 2_000, 4_000), (9, 2_000, 4_000)]
        {
            let d = backoff(attempt, policy, SEED).as_millis();
            assert!(d >= lo && d <= hi, "attempt {attempt}: {d}ms not in {lo}..={hi}");
        }
    }

    /// Six agents sharing a rate limit must not retry in lockstep.
    #[test]
    fn two_runs_with_different_seeds_do_not_back_off_in_lockstep() {
        let policy = RetryPolicy::default();
        let waits: Vec<u128> = (0..6).map(|s| backoff(3, policy, s).as_millis()).collect();
        let distinct: std::collections::BTreeSet<_> = waits.iter().collect();
        assert!(distinct.len() >= 5, "jitter must spread six runs apart: {waits:?}");
    }

    #[test]
    fn backoff_is_deterministic_for_the_same_attempt_and_seed() {
        let policy = RetryPolicy::default();
        assert_eq!(backoff(2, policy, 99), backoff(2, policy, 99));
    }

    #[test]
    fn a_policy_that_would_never_issue_a_request_is_rejected() {
        let p = RetryPolicy { max_attempts: 0, ..RetryPolicy::default() };
        assert!(p.validate().is_err());
        let q = RetryPolicy {
            base: Duration::from_secs(10),
            max_backoff: Duration::from_secs(1),
            ..RetryPolicy::default()
        };
        assert!(q.validate().unwrap_err().contains("max_backoff"));
        RetryPolicy::default().validate().expect("the default policy is valid");
        RetryPolicy::once().validate().expect("never-retry is valid");
    }

    #[test]
    fn every_failure_describes_itself_in_a_sentence() {
        let all = [
            status(529),
            WireFailure::Transport("tls handshake".into()),
            WireFailure::Timeout { after: Duration::from_secs(30) },
            WireFailure::TruncatedStream { events: 3 },
            WireFailure::MalformedToolUse { tool: "bash".into(), detail: "x".into() },
            WireFailure::Truncated { max_tokens: 100 },
        ];
        for f in all {
            let d = f.describe();
            assert!(d.len() > 10, "{f:?} -> {d:?}");
        }
    }
}
