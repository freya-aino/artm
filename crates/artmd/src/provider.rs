//! The one request this daemon makes on purpose.
//!
//! `artm provider check` asks whether a run would work: the endpoint resolves,
//! the credential authenticates, the model id exists for this organisation.
//! One `POST /v1/messages/count_tokens`, free and unmetered, and the only
//! reason this daemon links a provider at all now that the turn loop has moved
//! into [`artm-agent`](../../artm-agent/README.md).
//!
//! **Why it is still the daemon that answers.** The question is about an
//! *environment*: which credential resolves, which endpoint is reachable from
//! this machine. A harness the daemon spawns inherits that environment, so the
//! daemon is a true place to ask it and the cheapest one — a client has no
//! credential and must never gain a TLS stack, which ADR-0035 confined to one
//! leaf crate on purpose.
//!
//! **And why that is a wart.** The thing that calls a model is now
//! `artm-agent`, so the strictly correct answer comes from asking *it*. This
//! daemon keeps `artm-provider` and one function out of `artm-run`
//! (`settings::anthropic_config`) for this diagnostic and for nothing else.
//! Moving it to `artm-agent --check` would let the daemon drop both
//! dependencies entirely; it is named here rather than done quietly, because
//! removing a working verb from `artm` is a decision and not a cleanup.

use std::rc::Rc;

use artm_core::{ClientId, Result};
use artm_provider::AnthropicProvider;
use tokio::sync::mpsc;

use crate::runs::Deferred;

/// Reaching the provider, as something a test can replace.
///
/// A trait for the same reason the launcher it replaced was one: the real
/// implementation makes an HTTPS round trip, and every daemon test runs with no
/// network at all.
pub trait Prober: std::fmt::Debug {
    /// Reach the provider, fill in `status.probe`, and answer `to`.
    ///
    /// It does not return the answer because it cannot: one HTTPS round trip
    /// has to happen somewhere other than the daemon's only thread. The
    /// implementation spawns the request and sends the finished status down the
    /// [`Deferred`] channel; the daemon sends nothing in the meantime, so the
    /// client still sees exactly one reply to its request.
    fn probe(
        &mut self,
        to: ClientId,
        status: artm_proto::ProviderStatus,
        credential: artm_provider::Credential,
    ) -> Result<()>;

    /// Whether this daemon can reach a provider at all.
    ///
    /// Separate from [`Self::probe`] because it is answerable without making a
    /// request: it is what `--no-provider` says, and `artm provider check
    /// --no-probe` reports it without touching the network.
    fn reachable(&self) -> bool {
        true
    }
}

/// The real one: `artm-provider`, built the way a run builds it.
pub struct RealProber {
    cfg: Rc<artm_config::Loaded>,
    deferred: mpsc::UnboundedSender<Deferred>,
}

impl std::fmt::Debug for RealProber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealProber").finish_non_exhaustive()
    }
}

impl RealProber {
    #[must_use]
    pub const fn new(
        cfg: Rc<artm_config::Loaded>,
        deferred: mpsc::UnboundedSender<Deferred>,
    ) -> Self {
        Self { cfg, deferred }
    }
}

impl Prober for RealProber {
    /// One request to the provider, answered when it comes back.
    ///
    /// The provider is built the same way a harness builds it — the same
    /// config, the same credential, the same HTTP client settings — because a
    /// check that constructed its own would be checking something else. The
    /// seed is a constant: it only perturbs retry jitter, and a probe does not
    /// retry.
    fn probe(
        &mut self,
        to: ClientId,
        mut status: artm_proto::ProviderStatus,
        credential: artm_provider::Credential,
    ) -> Result<()> {
        let anthropic = artm_run::settings::anthropic_config(&self.cfg.config.provider)?;
        let provider = AnthropicProvider::new(anthropic, credential, 0)?;
        let deferred = self.deferred.clone();
        tokio::task::spawn_local(async move {
            let (outcome, latency) = provider.probe().await;
            status.probe = Some(artm_proto::ProbeReport {
                verdict: verdict_of(&outcome),
                detail: outcome.describe(),
                latency_ms: u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
            });
            tracing::info!(
                verdict = ?verdict_of(&outcome),
                latency_ms = latency.as_millis(),
                "a provider probe finished"
            );
            // A client that hung up while waiting is not an error: the send
            // fails or `dispatch` drops it, and either way nobody is owed
            // anything.
            let _ = deferred.send(Deferred {
                to,
                msg: artm_proto::DaemonMsg::ProviderStatus(Box::new(status)),
            });
        });
        Ok(())
    }
}

/// A prober that reaches nothing and says so.
///
/// Not a stub standing in for unfinished work: a daemon that cannot reach a
/// provider is a real situation — no credential, no network, a test — and the
/// message names it.
#[derive(Debug, Default)]
pub struct RefusingProber;

impl Prober for RefusingProber {
    fn reachable(&self) -> bool {
        false
    }

    fn probe(
        &mut self,
        to: ClientId,
        status: artm_proto::ProviderStatus,
        credential: artm_provider::Credential,
    ) -> Result<()> {
        let _ = (to, status, credential);
        Err(artm_core::Error::Unsupported(
            "this daemon cannot reach a provider, so there is nothing to probe".into(),
        ))
    }
}

/// How a probe's outcome reads on the wire.
///
/// A conversion rather than a `From`: `ProbeOutcome` is `artm-provider`'s and
/// `ProbeVerdict` is the protocol's, and neither crate should have to know the
/// other to keep its own vocabulary.
#[must_use]
pub const fn verdict_of(outcome: &artm_provider::ProbeOutcome) -> artm_proto::ProbeVerdict {
    use artm_proto::ProbeVerdict as V;
    use artm_provider::ProbeOutcome as O;
    match outcome {
        O::Accepted { .. } => V::Accepted,
        O::NotImplemented { .. } => V::NotImplemented,
        O::Unauthorized { .. } => V::Unauthorized,
        O::ModelRejected { .. } => V::ModelRejected,
        O::Unreachable { .. } => V::Unreachable,
    }
}
