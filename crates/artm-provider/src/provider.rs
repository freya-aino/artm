//! The one trait, and why its future is boxed.
//!
//! [`Provider`] is the seam between "artm is the harness" and "someone has to
//! talk to a model". There is one method and it is async, because a model call
//! is seconds of waiting on a socket and nothing else in artmd may block for
//! seconds.
//!
//! ## The future is `!Send`, on purpose
//!
//! artmd runs tokio's **current-thread** scheduler with a `LocalSet`. Every
//! crate below it owns its state behind `&mut self` with no locking, and the
//! multi-threaded scheduler would force `Send + 'static` on every task and
//! therefore a mutex around session state, to buy parallelism that per-pane
//! work does not need. So nothing here is `Send`, and that is the point: a
//! `Send` bound added for symmetry would propagate outward and eventually
//! require the lock the architecture exists to avoid.
//!
//! ## Why `Pin<Box<dyn Future>>` rather than `async fn`
//!
//! An `async fn` in a trait is more pleasant to write and would be `!Send` for
//! free, but it is not dyn-compatible, and artm genuinely needs
//! `Box<dyn Provider>`: the run loop picks a backend from configuration, and
//! the test suite substitutes [`crate::replay::ReplayProvider`] for the real
//! one. The alternatives are an enum that has to be edited for every backend,
//! or the `async-trait` crate — a dependency to generate the three lines an
//! implementor writes by hand. `Box::pin(async move { .. })` it is.

use std::future::Future;
use std::pin::Pin;

use artm_core::Result;

use crate::conv::{Conversation, ToolSet};
use crate::decision::TurnDecision;
use crate::interpret::CommandPolicy;
use crate::model::{Effort, Model};
use crate::usage::Ledger;

/// One turn's worth of question.
///
/// A borrow of the conversation rather than a clone of it: a conversation is
/// the whole transcript of a long run, and a provider has no business owning
/// one.
#[derive(Debug)]
pub struct TurnPrompt<'a> {
    pub conversation: &'a Conversation,
    /// The tools this turn is offered. Part of the cached prefix, so it should
    /// be the same on every turn of a run.
    pub tools: ToolSet,
    /// What artm will do with a command, which the model does not choose.
    pub policy: CommandPolicy,
}

impl<'a> TurnPrompt<'a> {
    #[must_use]
    pub const fn new(conversation: &'a Conversation) -> Self {
        Self {
            conversation,
            tools: ToolSet { bash: true },
            policy: CommandPolicy { async_after: None },
        }
    }
}

/// A future returning a turn decision. `!Send` by construction.
pub type TurnFuture<'a> = Pin<Box<dyn Future<Output = Result<TurnDecision>> + 'a>>;

/// A model behind one method.
///
/// `&mut self` because a provider keeps a ledger and an HTTP client, and
/// because serialising a run's calls through one mutable borrow is exactly the
/// no-locking discipline the rest of artm follows.
///
/// ## What `Err` means
///
/// `Err` is for *artm being wrong*: a missing credential, a model this
/// organisation cannot use, a request the API rejected as malformed, an
/// unimplemented path. The run should stop.
///
/// Everything the **model or the service** did — a decline, a turn with no
/// decision, a service that was unreachable after every retry worth making —
/// comes back as `Ok` with a [`crate::decision::Decision::Refused`], because
/// those are facts about a turn and the user needs to see them in the roster
/// with a reason attached. A provider failure is always reportable as a
/// `TaskState`; it is never a panic and never a bare error string.
pub trait Provider {
    /// A name for logs and for the status bar.
    fn name(&self) -> &'static str;

    /// The model this provider will use for the next turn.
    fn model(&self) -> Model;

    /// Effort for the next turn.
    fn effort(&self) -> Effort;

    /// Cumulative spend for this run.
    fn ledger(&self) -> &Ledger;

    /// Take one turn.
    fn turn<'a>(&'a mut self, prompt: &'a TurnPrompt<'a>) -> TurnFuture<'a>;
}

/// A boxed provider is a provider.
///
/// Without this, `Box<dyn Provider>` is a thing you can build and cannot use,
/// which makes "the run loop picks a backend from configuration" — the reason
/// this trait is dyn-compatible at all — not actually work. Generic over
/// `?Sized` so it covers both `Box<dyn Provider>` and a boxed concrete one.
impl<P: Provider + ?Sized> Provider for Box<P> {
    fn name(&self) -> &'static str {
        (**self).name()
    }

    fn model(&self) -> Model {
        (**self).model()
    }

    fn effort(&self) -> Effort {
        (**self).effort()
    }

    fn ledger(&self) -> &Ledger {
        (**self).ledger()
    }

    fn turn<'a>(&'a mut self, prompt: &'a TurnPrompt<'a>) -> TurnFuture<'a> {
        (**self).turn(prompt)
    }
}

/// Drive a provider future to completion on a current-thread runtime.
///
/// Here rather than in the tests because it documents the runtime contract: a
/// current-thread scheduler and a `LocalSet`, which is what artmd uses, and
/// which is the only configuration a `!Send` future will run under. Feature-gated
/// on `test` because production has a runtime already.
#[cfg(test)]
pub(crate) fn block_on<T>(fut: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, fut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conv::{OutputBrief, SystemPrompt};
    use artm_shell::Budget;

    #[test]
    fn a_prompt_defaults_to_offering_the_shell() {
        let brief: OutputBrief = Budget::default().into();
        let c = Conversation::new(SystemPrompt::harness(ToolSet::full(), brief), "do a thing");
        let p = TurnPrompt::new(&c);
        assert!(p.tools.bash);
        assert_eq!(p.policy.async_after, None);
        assert_eq!(p.conversation.len(), 1);
    }
}
