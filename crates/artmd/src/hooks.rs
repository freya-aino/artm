//! The hook points this daemon reaches, and why they do not run on its thread.
//!
//! `artm-config` defines six lifecycle points and
//! [artm-run](../../artm-run/src/hooks.rs) owns the executor that runs one.
//! Three of them are this daemon's: `daemon.post_start`, `session.post_create`
//! and the `worktree.post_create` that fires when `SpawnHarness` makes a
//! worktree for an agent. The other three belong to the process that owns a
//! run, which is [artm-agent](../../artm-agent/README.md).
//!
//! ## Why a queue rather than a call
//!
//! [`Daemon::handle`](crate::Daemon::handle) takes one message and returns the
//! messages it produced, with no I/O and no clock. A hook is a subprocess with
//! a timeout, and `artm-run`'s executor polls it with `std::thread::sleep` —
//! which is the right implementation for a process that has nothing else to do
//! and exactly wrong for an event loop that serves every other client. Calling
//! it from `handle` would stop every session in the daemon for up to
//! `timeout`, which defaults to thirty seconds.
//!
//! So the daemon **queues** a [`Dispatch`] and stays pure, [`crate::serve`]
//! drains the queue after each message, and each hook runs on a blocking
//! thread. That the data crosses a thread boundary is the one constraint that
//! shapes this module: everything in a `Dispatch` is owned and `Send`, which
//! is why it carries a point and a bag of strings rather than a borrow of the
//! session it came from.
//!
//! All three of this daemon's points are **host** hooks — there is no run to
//! borrow a sandbox profile from, and `worktree.post_create` exists in order to
//! touch the worktree that was just made — so no `!Send` sandbox backend is
//! involved and `spawn_blocking` is available. If a sandboxed point ever lands
//! here, that argument has to be made again rather than assumed.
//!
//! ## What `on_failure = "fail"` can and cannot mean here
//!
//! For a `run.*` point it aborts the lifecycle step, because the step is still
//! happening. For these three it cannot: the session exists and its client has
//! already been told so by the time the hook runs. A failure is therefore
//! logged at error level and journalled, and nothing is undone — which is
//! stated here, and in `artmd/SPEC.md`, rather than left for somebody to
//! discover from a hook that "did nothing".
//!
//! Undoing it would mean holding the reply until the hook finished, which is
//! the thirty-second stall above, and killing a session the user asked for
//! because a `direnv allow` exited non-zero is a worse product than telling
//! them it did.

use artm_run::HookVars;

/// One hook point to run, with everything it needs, owned.
#[derive(Debug, Clone)]
pub struct Dispatch {
    /// A point from `artm_config::schema::HOOK_POINTS`.
    ///
    /// `&'static str` rather than a `String`: every value is a literal in this
    /// crate, and the executor refuses a point it does not know, so a typo is
    /// a refusal at the one call site rather than a silently unmatched hook.
    pub point: &'static str,
    pub vars: HookVars,
}

impl Dispatch {
    #[must_use]
    pub fn new(point: &'static str, vars: HookVars) -> Self {
        Self { point, vars }
    }
}

/// Run one dispatched hook point to completion, on the calling thread.
///
/// Called from a blocking thread, never from the daemon's. `hooks` is the
/// configured list, filtered by the executor down to the entries that name this
/// point.
///
/// `allow_exec` is `true` for the reason `artm-agent` passes `true`: a
/// `[[hook]]` that survived `artm-config`'s layering came from the user's own
/// configuration or from a project they granted exec to, because the trust gate
/// strips the key otherwise. The parameter stays rather than being hard-coded
/// so that the decision is visible at the call site and testable here.
pub fn run(
    dispatch: &Dispatch,
    hooks: &[artm_config::schema::HookSpec],
    allow_exec: bool,
) -> Vec<artm_run::HookRecord> {
    let mut exec = artm_run::HookExecutor::new(allow_exec);
    match exec.run_point(dispatch.point, hooks, &dispatch.vars, None, None) {
        Ok(0) => {}
        Ok(n) => tracing::info!(point = dispatch.point, ran = n, "hooks ran"),
        // `Fail` reached this far as an `Err`, and there is nothing left to
        // abort: see the module docs. It is an error in the log and a record in
        // the journal below, which is the whole of what this daemon can do
        // about it.
        Err(e) => tracing::error!(point = dispatch.point, error = %e, "a hook failed"),
    }
    exec.journal().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::schema::{HookFailure, HookSpec};

    fn spec(point: &str, argv: &[&str]) -> HookSpec {
        HookSpec {
            on: point.to_owned(),
            run: argv.iter().map(|s| (*s).to_owned()).collect(),
            timeout: artm_config::schema::Millis(1_000),
            on_failure: HookFailure::Warn,
        }
    }

    fn vars() -> HookVars {
        HookVars { session: "work".to_owned(), ..HookVars::default() }
    }

    /// The gate, from this side of it: a host hook with no grant is journalled
    /// as not run, rather than run or silently skipped.
    #[test]
    fn a_host_hook_without_the_grant_is_recorded_as_not_run() {
        let hooks = vec![spec("session.post_create", &["/bin/true"])];
        let journal = run(&Dispatch::new("session.post_create", vars()), &hooks, false);
        assert_eq!(journal.len(), 1, "it is journalled either way: {journal:?}");
        assert!(!journal[0].outcome.is_ok(), "{:?}", journal[0].outcome);
    }

    /// A point nobody configured costs nothing and says nothing.
    #[test]
    fn a_point_with_no_hooks_runs_nothing() {
        let hooks = vec![spec("run.pre_start", &["/bin/true"])];
        let journal = run(&Dispatch::new("session.post_create", vars()), &hooks, true);
        assert!(journal.is_empty(), "a hook for another point must not run: {journal:?}");
    }

    /// A dispatch carries the session it is about, because the thread that runs
    /// it cannot ask.
    #[test]
    fn a_dispatch_owns_everything_the_hook_will_name() {
        let d = Dispatch::new("session.post_create", vars());
        let resolved = d.vars.to_vars();
        assert_eq!(resolved.get("session"), Some("work"));
    }
}
