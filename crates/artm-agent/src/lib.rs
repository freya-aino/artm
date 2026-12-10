//! The agentic domain: harnesses, task state, MCP brokering, worktrees and caches.
//!
//! This is the layer that makes artm a tool for driving agents rather than a
//! general multiplexer. Four ideas run through it:
//!
//! - **Harnesses are declarative.** A harness file describes how to launch an
//!   agent CLI and how to read its screen; the escape hatch is pointing it at
//!   your own wrapper script. See [`harness`] and [`template`].
//! - **MCP injection splits into render and deliver.** Every real vendor is some
//!   combination of those two primitives, so supporting a new agent is a TOML
//!   file rather than a code change. See [`mcp`].
//! - **State detection is heuristic, and says so.** Verdicts carry a confidence
//!   and a reason, `Unknown` is a real answer, and contradicting rules are
//!   detected rather than averaged. See [`classify`].
//! - **Destructive operations answer to numbered rules.** The rails in
//!   [`worktree::check_removable`] and [`cache::check_collectable`] are pure
//!   functions of observed state, so they are fully implemented and tested even
//!   where the git and filesystem calls behind them are not yet.

pub mod cache;
pub mod classify;
pub mod harness;
pub mod mcp;
pub mod template;
pub mod worktree;

pub use cache::{CacheBackend, CacheRoot, GcContext, GcRefusal, check_collectable};
pub use classify::{Progress, RuleClassifier, Signals, StateMachine, Transition, Verdict};
pub use harness::{Prepared, RunRequest, prepare};
pub use mcp::{Injection, ResolvedServer};
pub use template::{Vars, expand};
pub use worktree::{GitBackend, RemovalContext, Refusal, Worktree, check_removable};
