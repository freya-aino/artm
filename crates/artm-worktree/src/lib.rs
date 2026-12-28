//! Git worktree lifecycle: the isolation an agent run gets to work in.
//!
//! Two ideas run through this crate:
//!
//! - **artm tracks only the worktrees it made.** A worktree carries its
//!   [`Origin`], and anything artm did not create is reported rather than
//!   managed. See [`worktree`].
//! - **"Has anything changed here?" is its own question.** [`Changes`] is not a
//!   summary of [`Status`]: a status exists to decide whether a worktree may be
//!   deleted, and a change count exists to point somebody at the agent that has
//!   done something. See [`worktree::Changes`] for where the two definitions
//!   come apart, and note that neither is ever inferred — both are what `git`
//!   said when it was asked.
//! - **Destructive operations answer to numbered rules.** The rails in
//!   [`worktree::check_removable`] are pure functions of observed state, so they
//!   are fully tested independently of the `git` calls behind them, and a
//!   refusal names the rule it broke rather than failing vaguely.

pub mod template;
pub mod worktree;

pub use template::{Vars, expand};
pub use worktree::{
    Changes, GitBackend, Origin, Refusal, RemovalContext, Status, Worktree, check_removable,
};
