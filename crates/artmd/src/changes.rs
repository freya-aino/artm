//! Whether an agent has done anything yet: the daemon's only poll.
//!
//! Everything else this daemon reports is pushed to it. A pty writes, a child
//! exits, a harness reports a state; the daemon folds it and publishes an
//! event. **Git pushes nothing.** There is no inotify artm could trust across
//! a network filesystem, no hook a user has not installed, and no event in
//! `RunEvent` that could honestly carry "the working tree changed" — so the
//! only way to know is to ask, and the only way to keep knowing is to ask
//! again. This module is that, and the whole of its design is about not asking
//! often.
//!
//! ## What one sample costs
//!
//! Two `git` subprocesses per worktree: a `status --porcelain=v2
//! --untracked-files=normal` and a `rev-list --count`. See
//! [`artm_worktree::Changes`] for why those two and not the four that
//! [`artm_worktree::GitBackend::status`] runs. On a large repository the
//! status is the expensive half, and it is expensive in a way artm cannot
//! bound — it is a tree walk against an index artm did not write.
//!
//! ## What bounds it
//!
//! Four things, and each one is a different kind of bound:
//!
//! 1. **Nobody watching, nothing sampled.** The daemon polls only while a
//!    client that negotiated [`artm_proto::Features::WORKTREE_CHANGES`] is
//!    connected. A daemon holding ten sessions with no client attached pays
//!    nothing at all, which is the common case for a daemon that has been left
//!    running overnight.
//! 2. **A debounce per worktree.** [`POLL_INTERVAL_MS`] is 15 seconds, matching the
//!    figure `artm-worktree`'s own module doc has named since that crate was
//!    written. A worktree sampled within it is not sampled again.
//! 3. **A cap per sweep.** [`MAX_PER_SWEEP`] worktrees go out per tick, so a
//!    daemon with forty worktrees spreads its forks across ticks instead of
//!    launching eighty subprocesses in one. The order is round-robin by id, so
//!    no worktree starves.
//! 4. **One sample in flight per worktree.** A sample that is slow — exactly the
//!    case where asking again is worst — is never asked twice.
//!
//! The worst case is therefore `2 * MAX_PER_SWEEP` forks per tick while
//! somebody is looking, and `2 * n` forks per 15 seconds in the steady state
//! for `n` worktrees.
//!
//! ## Why it is a seam
//!
//! For the reason [`crate::remove`] is one: the work blocks and
//! [`Daemon::handle`](crate::Daemon::handle) must not. A [`Job`] owns
//! everything the thread needs, the thread answers with a [`Sample`], and the
//! daemon absorbs it on its own thread. A failed sample is a `None` rather than
//! an error, because *unknown* is a value this mechanism has to be able to
//! carry: a worktree whose status could not be read must render as nothing,
//! never as clean.

use std::path::PathBuf;

use artm_core::{Result, WorktreeId};

/// How long a sample is good for.
///
/// Fifteen seconds. Short enough that a sidebar reflects an agent's first
/// written file within one glance, long enough that a human reading the screen
/// never notices the difference. It is not configurable yet, and naming that is
/// better than inventing a key nothing has asked for.
pub const POLL_INTERVAL_MS: u64 = 15_000;

/// How many worktrees may be sampled in one sweep.
///
/// Four, which is two to eight subprocesses. A machine that can run an agent
/// can run those; eighty at once is a different proposition, and the number of
/// worktrees a daemon holds grows with how long it has been up.
pub const MAX_PER_SWEEP: usize = 4;

/// One worktree to sample, with everything the thread needs, owned.
///
/// Nothing here borrows the daemon, for [`crate::remove::Job`]'s reason: the
/// thread cannot ask it anything, and a value read a second later would
/// describe a different moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub worktree: WorktreeId,
    pub path: PathBuf,
    /// The repository the worktree belongs to. Its `.git` is checked against
    /// this before git runs there; see `GitBackend::changes_in`.
    pub repo: PathBuf,
    /// The ref the worktree was branched from, which is what `commits` is
    /// counted against. `None` for one artm adopted: nobody recorded a base,
    /// and inventing one would be a heuristic.
    pub base: Option<String>,
}

/// What a finished sample tells the daemon.
///
/// `changes: None` is a sample that **failed**, and it is as much an answer as
/// a successful one: it clears the in-flight flag so the next sweep may try
/// again, and it leaves whatever was last known in place rather than replacing
/// it with zeros.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub worktree: WorktreeId,
    pub changes: Option<artm_worktree::Changes>,
}

/// Whatever samples a worktree.
///
/// A trait for [`crate::remove::Remover`]'s reason: the real one forks `git`
/// twice per worktree, and every daemon test runs with no repository.
pub trait Sampler: std::fmt::Debug {
    /// Start sampling these worktrees. Returns before any of them is done.
    fn sample(&mut self, jobs: Vec<Job>) -> Result<()>;
}

/// The real one: `git`, on a blocking thread.
pub struct RealSampler {
    samples: tokio::sync::mpsc::UnboundedSender<Sample>,
}

impl std::fmt::Debug for RealSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealSampler").finish_non_exhaustive()
    }
}

impl RealSampler {
    #[must_use]
    pub const fn new(samples: tokio::sync::mpsc::UnboundedSender<Sample>) -> Self {
        Self { samples }
    }
}

impl Sampler for RealSampler {
    fn sample(&mut self, jobs: Vec<Job>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        let samples = self.samples.clone();
        // One task for the whole sweep rather than one per worktree: the cap is
        // on how much work goes out, and four tasks that each fork twice are
        // four ways to be surprised by a thread pool for no gain.
        tokio::task::spawn_blocking(move || {
            // A fresh backend, like the remover's and for the same reason:
            // `GitBackend` is not `Send` by declaration and `GitCli` holds
            // nothing, so constructing one here costs nothing.
            let git = artm_worktree::worktree::GitCli::new();
            for job in jobs {
                let changes = perform(&git, &job);
                // A daemon that stopped while a sample was running is not an
                // error; the receiver is gone and nobody is owed anything.
                if samples.send(Sample { worktree: job.worktree, changes }).is_err() {
                    break;
                }
            }
        });
        Ok(())
    }
}

/// A sampler that samples nothing.
///
/// The default, and not a stub for unfinished work: a daemon with no `git`, or
/// a test, genuinely cannot sample a worktree. It reports nothing rather than
/// failing, because nothing is exactly what the client should then be told —
/// an unknown, which draws as no marker at all.
#[derive(Debug, Default)]
pub struct NoSampler;

impl Sampler for NoSampler {
    fn sample(&mut self, jobs: Vec<Job>) -> Result<()> {
        let _ = jobs;
        Ok(())
    }
}

/// One worktree's sample: ask git, and turn a failure into an unknown.
///
/// Separated from [`RealSampler`] so the one decision in it — that an error
/// becomes `None` and is logged at `debug` rather than `warn` — can be read and
/// tested in one place. `debug` because the common cause is a worktree a user
/// has just removed by hand, which is not a fault.
#[must_use]
pub fn perform(git: &dyn artm_worktree::GitBackend, job: &Job) -> Option<artm_worktree::Changes> {
    match git.changes_in(&job.repo, &job.path, job.base.as_deref()) {
        Ok(changes) => Some(changes),
        Err(e) => {
            tracing::debug!(
                worktree = %job.worktree,
                path = %job.path.display(),
                error = %e,
                "a worktree's changes could not be sampled"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;

    #[derive(Debug)]
    struct Scripted(std::cell::Cell<bool>);

    impl artm_worktree::GitBackend for Scripted {
        fn version(&self) -> Result<String> {
            Ok("git version 2.43.0".to_owned())
        }
        fn list_worktrees(
            &self,
            _repo: &std::path::Path,
        ) -> Result<Vec<(PathBuf, Option<String>, String)>> {
            Ok(Vec::new())
        }
        fn status(&self, _worktree: &std::path::Path) -> Result<artm_worktree::Status> {
            Ok(artm_worktree::Status::default())
        }
        fn changes(
            &self,
            _worktree: &std::path::Path,
            _base: Option<&str>,
        ) -> Result<artm_worktree::Changes> {
            if self.0.get() {
                Ok(artm_worktree::Changes { uncommitted: 2, commits: 1 })
            } else {
                Err(artm_core::Error::NotFound("gone".into()))
            }
        }
        fn add_worktree(
            &self,
            _repo: &std::path::Path,
            _path: &std::path::Path,
            _branch: &str,
            _from: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }
        fn remove_worktree(&self, _repo: &std::path::Path, _path: &std::path::Path) -> Result<()> {
            Ok(())
        }
        fn prune(&self, _repo: &std::path::Path) -> Result<()> {
            Ok(())
        }
    }

    fn job() -> Job {
        Job {
            worktree: WorktreeId::from_parts(1, 1),
            path: PathBuf::from("/wt/feat"),
            repo: PathBuf::from("/repo"),
            base: Some("main".to_owned()),
        }
    }

    /// The whole reason this returns an `Option`. A git that cannot answer must
    /// become an unknown and not a zero: a client told "0 changes" would draw a
    /// worktree as examined and clean when nobody has examined it.
    #[test]
    fn a_sample_that_fails_is_unknown_rather_than_clean() {
        let git = Scripted(std::cell::Cell::new(false));
        assert_eq!(perform(&git, &job()), None);
    }

    #[test]
    fn a_sample_that_succeeds_carries_what_git_said() {
        let git = Scripted(std::cell::Cell::new(true));
        assert_eq!(
            perform(&git, &job()),
            Some(artm_worktree::Changes { uncommitted: 2, commits: 1 })
        );
    }

    /// An empty sweep must not reach for a thread. `sample` is called from the
    /// tick, which runs sixty times a second with a pane open, and the common
    /// case is that nothing is due.
    #[test]
    fn an_empty_sweep_spawns_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut s = RealSampler::new(tx);
        s.sample(Vec::new()).expect("an empty sweep is not an error");
        assert!(rx.try_recv().is_err(), "nothing was sampled, so nothing came back");
    }
}
