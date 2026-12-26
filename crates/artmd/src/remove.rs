//! Removing a worktree: the one destructive thing this daemon does.
//!
//! `artm worktree rm` is the only way a worktree is removed. Not killing a
//! session, not an agent exiting, not an age-based prune: **artm removes a
//! worktree because somebody asked**. A kill is a routine keystroke and an
//! agent that exited is often exactly the one whose work has not been looked at
//! yet, so a side-effect removal would eventually delete something somebody
//! wanted on a day they were not thinking about worktrees.
//!
//! ## Why it is a seam, and why it is off the thread
//!
//! A removal is four steps, and three of them are subprocesses:
//!
//! 1. `git status --porcelain=v2` on the worktree, and `git worktree list` on
//!    the repository. The rails need both: `check_removable` with no status
//!    refuses with `StatusUnknown`, because *no status means no decision*, and
//!    a path git does not list is a directory artm must not delete.
//! 2. [`artm_worktree::check_removable`], which is pure, and whose answer is a
//!    **list** — every reason, not the first.
//! 3. The `worktree.pre_remove` hook, which must run **before** the removal and
//!    may take its configured timeout.
//! 4. `git worktree remove`, run in the repository rather than in the worktree,
//!    because removing the directory a process is standing in is how a shell
//!    ends up with a cwd that no longer exists.
//!
//! Steps 1, 3 and 4 block. [`Daemon::handle`](crate::Daemon::handle) must not,
//! so what the daemon does is the pure part — resolve the record, count the
//! sessions working in it, decide `explicit` — and hand over a [`Job`] that
//! owns everything the work needs. The job runs on a blocking thread and
//! answers through two channels: the client's reply, and the one fact the
//! daemon must learn, which is that the record is gone.
//!
//! That the hook sits *between* the decision and the deletion is what forces
//! this shape. A hook queued the way [`crate::hooks`] queues the others would
//! run after the removal it was supposed to precede, which is not a late hook
//! but a wrong one.

use std::path::PathBuf;

use artm_core::{ClientId, Result, WorktreeId};
use artm_worktree::worktree::{GitBackend, RemovalContext, Worktree};

use crate::runs::Deferred;

/// One removal, with everything it needs, owned.
///
/// Every field is a copy made while the daemon had the answer in scope.
/// Nothing here borrows the daemon, because the thread that runs it cannot ask
/// the daemon anything — and because a value read a second later would describe
/// a different moment than the decision was made in.
#[derive(Debug, Clone)]
pub struct Job {
    pub worktree: Worktree,
    /// Where `git worktree remove` runs.
    pub repo: PathBuf,
    /// The configured worktree root, which the path rails check against.
    pub root: PathBuf,
    /// Sessions with a pane working inside this worktree. A removal with any is
    /// refused, and the number is what says so.
    pub active_sessions: usize,
    pub include_adopted: bool,
    /// The configured hooks, for the `worktree.pre_remove` point.
    pub hooks: Vec<artm_config::schema::HookSpec>,
    pub now_ms: u64,
}

/// What a finished removal tells the daemon.
///
/// Only the successful case carries a consequence: a refused removal leaves
/// everything as it was, and the client has already been told why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub worktree: WorktreeId,
    pub removed: bool,
}

/// Whatever performs a removal.
///
/// A trait for the reason [`crate::provider::Prober`] is one: the real
/// implementation runs `git` three times and the user's own hook, and every
/// daemon test runs with no repository and no permission to fork.
pub trait Remover: std::fmt::Debug {
    /// Start the removal and answer `to` when it is finished.
    ///
    /// It returns before the work is done, like the probe does, and for the
    /// same reason: the answer cannot be produced on this thread.
    fn remove(&mut self, to: ClientId, job: Job) -> Result<()>;
}

/// The real one: `git`, the rails, the hook, and `git` again.
pub struct RealRemover {
    deferred: tokio::sync::mpsc::UnboundedSender<Deferred>,
    outcomes: tokio::sync::mpsc::UnboundedSender<Outcome>,
}

impl std::fmt::Debug for RealRemover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealRemover").finish_non_exhaustive()
    }
}

impl RealRemover {
    #[must_use]
    pub const fn new(
        deferred: tokio::sync::mpsc::UnboundedSender<Deferred>,
        outcomes: tokio::sync::mpsc::UnboundedSender<Outcome>,
    ) -> Self {
        Self { deferred, outcomes }
    }
}

impl Remover for RealRemover {
    fn remove(&mut self, to: ClientId, job: Job) -> Result<()> {
        let deferred = self.deferred.clone();
        let outcomes = self.outcomes.clone();
        // A fresh backend rather than the daemon's: `GitBackend` is not `Send`
        // by declaration, and `GitCli` holds nothing, so constructing one here
        // costs nothing and keeps the bound off the trait that every test
        // implements.
        tokio::task::spawn_blocking(move || {
            let git = artm_worktree::worktree::GitCli::new();
            let (removal, removed) = perform(&git, &job);
            let _ = outcomes.send(Outcome { worktree: job.worktree.id, removed });
            // The listing the client gets back is built by the daemon, which
            // owns the table; this reply carries the result and an empty
            // listing, and `serve` fills the listing in before sending it. A
            // thread that guessed at the table's contents would be answering
            // with a second-hand copy of state it does not own.
            let _ = deferred.send(Deferred {
                to,
                msg: artm_proto::DaemonMsg::WorktreeList {
                    worktrees: Vec::new(),
                    removal: Some(removal),
                },
            });
        });
        Ok(())
    }
}

/// A remover that removes nothing and says so.
///
/// Not a stub for unfinished work: a daemon with no git, or a test, genuinely
/// cannot remove a worktree, and the message names that rather than implying
/// the request was malformed.
#[derive(Debug, Default)]
pub struct RefusingRemover;

impl Remover for RefusingRemover {
    fn remove(&mut self, to: ClientId, job: Job) -> Result<()> {
        let _ = (to, job);
        Err(artm_core::Error::Unsupported(
            "this daemon cannot remove a worktree: it has no git backend to remove one with".into(),
        ))
    }
}

/// The removal itself: sample, decide, hook, delete.
///
/// Separated from [`RealRemover`] so the sequence can be read in one place and
/// tested against a scripted backend. It returns what to tell the client and
/// whether the worktree is gone.
pub fn perform(git: &dyn GitBackend, job: &Job) -> (artm_proto::RemovalResult, bool) {
    let id = job.worktree.id;

    // Step 1. Both samples, and a failure to sample is a refusal rather than an
    // error: "I could not tell whether this was safe" and "this was not safe"
    // have the same correct consequence, and only one of them needs a new
    // message type.
    let listed = match git.list_worktrees(&job.repo) {
        Ok(list) => list.iter().any(|(path, _, _)| *path == job.worktree.path),
        Err(e) => {
            return (
                refused(id, vec![format!("git could not list this repository's worktrees: {e}")]),
                false,
            );
        }
    };
    // Pinned to the repository: the worktree is sandbox-writable, so its own
    // `.git` is checked against the repository's record before git runs there.
    let status = match git.status_in(&job.repo, &job.worktree.path) {
        Ok(st) => Some(st),
        Err(e) => {
            tracing::warn!(%id, error = %e, "a worktree's status could not be sampled");
            None
        }
    };

    // Step 2. The rails. `explicit` is true because this request came from a
    // person naming this worktree: it relaxes the origin and age rules, which
    // exist for *automatic* pruning, and relaxes none of the safety ones.
    let worktree = Worktree { status, ..job.worktree.clone() };
    let mut refusals = artm_worktree::check_removable(&RemovalContext {
        worktree: &worktree,
        status,
        active_sessions: job.active_sessions,
        // Not sampled. A `/proc` walk for cwds and open descriptors inside the
        // path is the honest implementation and this daemon does not have one,
        // so the rail that would use it is left unfed rather than fed a `None`
        // that reads like "nothing is in there". `active_sessions` covers the
        // case artm can actually see, which is a pane working in it.
        processes_inside: None,
        listed_by_git: listed,
        configured_root: &job.root,
        now_ms: job.now_ms,
        min_age_ms: 0,
        explicit: true,
        include_adopted: job.include_adopted,
    });
    // Name the ignored files a removal would delete, where git can say.
    if refusals.iter().any(|r| matches!(r, artm_worktree::Refusal::IgnoredFiles { .. }))
        && let Ok(paths) = git.ignored_in(&job.repo, &job.worktree.path)
    {
        artm_worktree::worktree::name_ignored(&mut refusals, &paths, 8);
    }
    if !refusals.is_empty() {
        return (
            refused(id, refusals.iter().map(std::string::ToString::to_string).collect()),
            false,
        );
    }

    // Step 3. The hook, before the deletion, on this thread.
    let dispatch = crate::hooks::Dispatch::new(
        "worktree.pre_remove",
        artm_run::HookVars {
            run_id: String::new(),
            session: String::new(),
            worktree: job.worktree.path.clone(),
            run_dir: PathBuf::new(),
            branch: job.worktree.branch.clone().unwrap_or_default(),
            state: String::new(),
            extra: std::collections::BTreeMap::new(),
        },
    );
    let journal = crate::hooks::run(&dispatch, &job.hooks, true);
    if journal.iter().any(|r| !r.outcome.is_ok()) {
        // Here `on_failure` can mean what it says, because the thing it would
        // prevent has not happened yet. A `pre_remove` hook exists to save
        // something — push a branch, copy a build cache — and removing the
        // worktree after it failed would destroy exactly what it was protecting.
        let mut reasons =
            vec!["the worktree.pre_remove hook failed, so nothing was removed".to_owned()];
        reasons.extend(
            journal.iter().filter(|r| !r.outcome.is_ok()).map(|r| format!("{:?}", r.outcome)),
        );
        return (refused(id, reasons), false);
    }

    // Step 4. The deletion, through git, in the repository.
    match git.remove_worktree(&job.repo, &job.worktree.path) {
        Ok(()) => {
            tracing::info!(%id, path = %job.worktree.path.display(), "a worktree was removed");
            (artm_proto::RemovalResult { worktree: id, refusals: Vec::new() }, true)
        }
        Err(e) => (refused(id, vec![format!("git refused to remove it: {e}")]), false),
    }
}

fn refused(worktree: WorktreeId, refusals: Vec<String>) -> artm_proto::RemovalResult {
    artm_proto::RemovalResult { worktree, refusals }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::{Key, WorkspaceId};
    use artm_worktree::worktree::{Origin, Status};

    /// A backend with answers written down, and a record of what it was asked.
    #[derive(Debug, Default)]
    struct ScriptedGit {
        listed: bool,
        status: Option<Status>,
        status_err: bool,
        removed: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl GitBackend for ScriptedGit {
        fn version(&self) -> Result<String> {
            Ok("git version 2.45.0".to_owned())
        }
        fn list_worktrees(
            &self,
            _repo: &std::path::Path,
        ) -> Result<Vec<(PathBuf, Option<String>, String)>> {
            Ok(if self.listed {
                vec![(PathBuf::from("/wt/root/fix"), Some("fix".to_owned()), "abc".to_owned())]
            } else {
                Vec::new()
            })
        }
        fn status(&self, _worktree: &std::path::Path) -> Result<Status> {
            if self.status_err {
                return Err(artm_core::Error::Unsupported("no git here".into()));
            }
            Ok(self.status.unwrap_or_default())
        }
        fn changes(
            &self,
            _worktree: &std::path::Path,
            _base: Option<&str>,
        ) -> Result<artm_worktree::Changes> {
            if self.status_err {
                return Err(artm_core::Error::Unsupported("no git here".into()));
            }
            Ok(artm_worktree::Changes::of(&self.status.unwrap_or_default(), 0))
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
        fn remove_worktree(&self, _repo: &std::path::Path, path: &std::path::Path) -> Result<()> {
            self.removed.borrow_mut().push(path.to_path_buf());
            Ok(())
        }
        fn prune(&self, _repo: &std::path::Path) -> Result<()> {
            Ok(())
        }
    }

    fn job() -> Job {
        Job {
            worktree: Worktree {
                id: <WorktreeId as Key>::from_parts(1, 1),
                workspace: WorkspaceId::from_parts(0, 1),
                path: PathBuf::from("/wt/root/fix"),
                branch: Some("fix".to_owned()),
                head: String::new(),
                origin: Origin::CreatedByArtm { from_ref: "main".to_owned() },
                locked: false,
                created_ms: 0,
                last_seen_ms: 0,
                status: None,
            },
            repo: PathBuf::from("/repo"),
            root: PathBuf::from("/wt/root"),
            active_sessions: 0,
            include_adopted: false,
            hooks: Vec::new(),
            now_ms: 1_000,
        }
    }

    #[test]
    fn a_clean_worktree_nobody_is_using_is_removed_through_git() {
        let git = ScriptedGit { listed: true, ..ScriptedGit::default() };
        let (result, removed) = perform(&git, &job());
        assert!(result.refusals.is_empty(), "{:?}", result.refusals);
        assert!(removed);
        assert_eq!(git.removed.borrow().as_slice(), [PathBuf::from("/wt/root/fix")]);
    }

    /// The rails report everything, and this is the test that it is everything
    /// rather than the first thing.
    #[test]
    fn a_dirty_worktree_in_use_is_refused_with_every_reason_at_once() {
        let git = ScriptedGit {
            listed: true,
            status: Some(Status { modified: 2, ahead: 1, has_upstream: true, ..Status::default() }),
            ..ScriptedGit::default()
        };
        let mut j = job();
        j.active_sessions = 1;
        let (result, removed) = perform(&git, &j);
        assert!(!removed);
        assert!(git.removed.borrow().is_empty(), "nothing may be deleted on a refusal");
        let joined = result.refusals.join(" | ");
        assert!(joined.contains("uncommitted") || joined.contains("dirty"), "{joined}");
        assert!(joined.to_lowercase().contains("session"), "{joined}");
        assert!(result.refusals.len() >= 2, "every reason, not the first: {joined}");
    }

    /// Rule 6: a path git does not list is a directory artm must not delete,
    /// however confident its own table is.
    #[test]
    fn a_path_git_does_not_list_is_never_deleted() {
        let git = ScriptedGit { listed: false, ..ScriptedGit::default() };
        let (result, removed) = perform(&git, &job());
        assert!(!removed);
        assert!(git.removed.borrow().is_empty());
        assert!(
            result.refusals.iter().any(|r| r.contains("worktree list")),
            "{:?}",
            result.refusals
        );
    }

    /// No status means no decision, which is the rails' rule and the honest
    /// answer when `git status` itself failed.
    #[test]
    fn a_worktree_whose_status_cannot_be_read_is_refused_rather_than_assumed_clean() {
        let git = ScriptedGit { listed: true, status_err: true, ..ScriptedGit::default() };
        let (result, removed) = perform(&git, &job());
        assert!(!removed);
        assert!(git.removed.borrow().is_empty());
        assert!(!result.refusals.is_empty());
    }

    /// A `pre_remove` hook exists to save something; removing the worktree
    /// after it failed would destroy what it was protecting.
    #[test]
    fn a_failing_pre_remove_hook_stops_the_removal() {
        let git = ScriptedGit { listed: true, ..ScriptedGit::default() };
        let mut j = job();
        j.hooks.push(artm_config::schema::HookSpec {
            on: "worktree.pre_remove".to_owned(),
            // A path that cannot be executed, so this test forks nothing.
            run: vec!["/nonexistent/artm-no-such-hook".to_owned()],
            ..artm_config::schema::HookSpec::default()
        });
        let (result, removed) = perform(&git, &j);
        assert!(!removed);
        assert!(git.removed.borrow().is_empty(), "the worktree must survive its hook failing");
        assert!(result.refusals.iter().any(|r| r.contains("pre_remove")), "{:?}", result.refusals);
    }
}
