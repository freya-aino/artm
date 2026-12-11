//! Git worktree lifecycle: the isolation an agent run gets to work in.
//!
//! Two ideas run through this crate:
//!
//! - **artm tracks only the worktrees it made.** A worktree carries its
//!   [`Origin`], and anything artm did not create is reported rather than
//!   managed. See [`worktree`].
//! - **Destructive operations answer to numbered rules.** The rails in
//!   [`worktree::check_removable`] are pure functions of observed state, so they
//!   are fully tested independently of the `git` calls behind them, and a
//!   refusal names the rule it broke rather than failing vaguely.

pub mod template;
pub mod worktree;

pub use template::{Vars, expand};
pub use worktree::{GitBackend, Origin, Refusal, RemovalContext, Worktree, check_removable};
