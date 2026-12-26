//! Making a worktree for an agent, off the event loop.
//!
//! `git worktree add` checks out a whole tree. On a large repository that is
//! seconds, and it used to run inside [`Daemon::handle`](crate::Daemon::handle)
//! on the one thread that serves every client and drains every pane — so
//! starting an agent froze every session in the daemon until git was done.
//!
//! The shape is the one [`crate::remove`] uses. The daemon does the pure part —
//! resolve the harness, name the branch, compute the path — and hands an
//! [`AddJob`] that owns everything the work needs to an [`Adder`]. The real
//! adder runs `git` on a blocking thread and answers with an [`Added`] on a
//! channel that `serve` reads and hands to
//! [`Daemon::worktree_added`](crate::Daemon::worktree_added), which records
//! the worktree and starts the harness — or tells the client why not.
//!
//! The default, [`InlineAdder`], does the work on the calling thread through
//! the daemon's own injected [`GitBackend`]. It exists for the daemon's tests,
//! whose `git` is scripted and instant; production installs [`RealAdder`].

use std::path::PathBuf;

use artm_core::Result;
use artm_worktree::worktree::GitBackend;

/// One `git worktree add`, with everything it needs, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddJob {
    /// The repository the worktree is added to.
    pub repo: PathBuf,
    /// Where the worktree goes.
    pub path: PathBuf,
    pub branch: String,
    /// The ref a new branch starts from.
    pub from: String,
}

/// What a finished job tells the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    /// Which pending spawn this answers. Minted by the daemon.
    pub ticket: u64,
    pub job: AddJob,
    /// `Err` carries git's own sentence, for the refusal the client reads.
    pub result: std::result::Result<(), String>,
}

/// Whatever performs a `git worktree add`.
pub trait Adder: std::fmt::Debug {
    /// Start the job. `Some` is an answer now; `None` means the answer comes
    /// later, as an [`Added`] on [`Self::completions`]' channel.
    ///
    /// `git` is the daemon's injected backend, for an adder that works inline.
    fn add(&mut self, ticket: u64, job: AddJob, git: &dyn GitBackend) -> Option<Added>;

    /// The channel later answers arrive on, taken once by `serve`.
    fn completions(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<Added>> {
        None
    }
}

/// The two `git` calls, in order.
///
/// `list_worktrees` first because it is the cheapest question that fails for
/// every reason a worktree cannot be made here — not a repository, no git, a
/// git too old — and asking it first means the refusal names the cause
/// instead of being whatever `worktree add` said.
fn perform(git: &dyn GitBackend, job: &AddJob) -> Result<()> {
    git.list_worktrees(&job.repo)?;
    git.add_worktree(&job.repo, &job.path, &job.branch, Some(&job.from))
}

/// Does the work on the calling thread, through the daemon's backend.
#[derive(Debug, Default)]
pub struct InlineAdder;

impl Adder for InlineAdder {
    fn add(&mut self, ticket: u64, job: AddJob, git: &dyn GitBackend) -> Option<Added> {
        let result = perform(git, &job).map_err(|e| e.to_string());
        Some(Added { ticket, job, result })
    }
}

/// Runs `git` on a blocking thread and answers on a channel.
pub struct RealAdder {
    tx: tokio::sync::mpsc::UnboundedSender<Added>,
    rx: Option<tokio::sync::mpsc::UnboundedReceiver<Added>>,
}

impl std::fmt::Debug for RealAdder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealAdder").finish_non_exhaustive()
    }
}

impl Default for RealAdder {
    fn default() -> Self {
        Self::new()
    }
}

impl RealAdder {
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self { tx, rx: Some(rx) }
    }
}

impl Adder for RealAdder {
    fn add(&mut self, ticket: u64, job: AddJob, _git: &dyn GitBackend) -> Option<Added> {
        let tx = self.tx.clone();
        // A fresh backend rather than the daemon's, for `RealRemover`'s
        // reason: `GitBackend` is not `Send` by declaration, and `GitCli`
        // holds nothing worth sharing.
        tokio::task::spawn_blocking(move || {
            let git = artm_worktree::worktree::GitCli::new();
            let result = perform(&git, &job).map_err(|e| e.to_string());
            let _ = tx.send(Added { ticket, job, result });
        });
        None
    }

    fn completions(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<Added>> {
        self.rx.take()
    }
}
