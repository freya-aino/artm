//! One agent, one context, one chat.
//!
//! `artm-agent` is the harness. It runs **one** agent: one model, one
//! conversation, one thread of work, in a worktree and a sandbox of its own.
//! Its interface is a chat rather than a shell, and that is the whole point of
//! it being a separate program.
//!
//! ## Why this is a process and not a mode of the daemon
//!
//! The daemon used to run the turn loop in-process, and the client used to show
//! you the agent's bash. Three things fall out of moving the loop here, and the
//! third is the one that mattered:
//!
//! 1. **The isolation goes where the agent is.** A harness that owns its own
//!    worktree and its own sandbox can be reasoned about on its own, and killed
//!    on its own.
//! 2. **artm's own agent goes through the same door as everybody else's.** It
//!    is a `[[harness]]` entry, it reports its state through
//!    [`crate::report`], and the multiplexer herds it exactly as it herds
//!    `claude` or `codex`. A product that treats its own agent as a special
//!    case has two code paths for one job, and the foreign one rots.
//! 3. **There is no turn protocol to design.** Answering a question, the turn
//!    stream, the shell lease: `artm-proto`'s ADR-0023 reserved eight feature
//!    bits for all of it and deliberately did not specify it, because nobody
//!    knew what the conversation between the two processes looked like. If the
//!    conversation lives *inside* the harness, there is no such conversation:
//!    the chat owns the transcript and the composer, and the multiplexer
//!    mirrors a pane like any other. The bits stay unspent.
//!
//! ## What is here
//!
//! - [`chat`] — the transcript: entries, elision, wrapping. Pure.
//! - [`composer`] — the line you type into. Pure, and the one place that does
//!   arithmetic on byte offsets.
//! - [`flags`] — `--vendor`, `--model` and `--effort` laid over
//!   `provider.toml`. Pure.
//! - [`report`] — telling a multiplexer what this agent is doing, when there is
//!   one to tell.
//! - [`driver`] — the loop: a task that owns the run, the provider and the
//!   shell, and speaks to the interface over two channels.
//! - [`mode`] — auto, ask or plan: how much the agent may do unasked.
//! - [`pane`] — the standing facts beside the chat: what has changed in the
//!   worktree, and what the shell is running this second.
//! - [`screen`] — the chat and a composer, composed into a terminal.
//!
//! ## What has never run
//!
//! No turn has ever reached a model from here, for the same reason as
//! everywhere else in this workspace: the machine it was built on has no API
//! key. Every path up to the request is driven by tests —
//! `artm_provider::ReplayProvider` on one side and a stub shell on the other —
//! and the request itself is `artm-provider`'s, which is tested against
//! recorded responses. What is untried is the live call, and the honest way to
//! say that is to say it.

pub mod chat;
pub mod command;
pub mod composer;
pub mod driver;
pub mod facts;
pub mod flags;
pub mod mode;
pub mod pane;
pub mod report;
pub mod screen;
pub mod select;
pub mod theme;
pub mod tripwire;
pub mod vendors;

pub use chat::{Chat, Entry};
pub use command::{Command, Parsed};
pub use composer::Composer;
pub use driver::{Control, Harness, Update};
pub use facts::Facts;
pub use mode::Mode;
pub use pane::Pane;
pub use report::Reporter;
pub use screen::{Action, Ui};
pub use theme::Palette;
