//! The agent run: its turn loop, its state machine, and the floor queue.
//!
//! This is the keystone. Five crates below it are each complete and none of them
//! knows about the others: `artm-provider` turns a model call into a structured
//! decision, `artm-shell` runs a command in a framed bash and says exactly what
//! happened, `artm-sandbox` decides what that command can reach,
//! `artm-worktree` gives it somewhere to work and refuses to delete it
//! afterwards, `artm-config` says what the user asked for. This crate is where
//! they meet, and its job is **composition, not invention**: almost every rule
//! it enforces is somebody else's rule, applied at the one place where all the
//! information is in scope.
//!
//! ## The loop
//!
//! ```text
//! TurnPrompt -> provider.turn() -> into_request(budget) -> shell dispatch
//!            -> push_assistant(reply) -> a tool_result for every tool_use id
//!            -> repeat
//! ```
//!
//! `bash` is a command and the run keeps working. `ask_user` suspends it as
//! `AwaitingInput` and the shell is simply free, because a question never
//! touches the PTY. `finish` ends it as `Finished`, which is **not** terminal —
//! answering a finished run puts it back to work. A refusal becomes a
//! `TaskState` with a reason the user can read. See [`turn`].
//!
//! ## What the pivot bought, and where it is spent
//!
//! artm used to launch somebody else's coding agent on a pty and work out what
//! it was doing from the bytes on screen: twenty-four rules, a priority order, a
//! debounce window and a flap guard, to answer one question — *is this agent
//! waiting for me?* [`state::Run::record_decision`] answers it by copying a
//! field. There is no rule in this crate that reads output, no timer that
//! promotes a state, and no heuristic anywhere. `AwaitingInput` is set because
//! the model called `ask_user`, and `Confidence::Certain` beside it is an honest
//! claim rather than a hopeful one — recomputed from the provider's own
//! `Derivation` list rather than trusted, because the claim is the product.
//!
//! ## What is here
//!
//! | Module | What it owns |
//! |---|---|
//! | [`turn`] | The loop, and the [`ShellSide`] seam that makes it testable |
//! | [`state`] | [`Run`]: the state machine, the conversation, the tool-result accounting |
//! | [`floor`] | [`FloorQueue`]: turn slots, fairness, and the shared provider gate |
//! | [`limits`] | [`Limits`]: the ceilings that were reported and are now enforced |
//! | [`settings`] | Configuration in, components out; `provider.effort` is mapped here |
//! | [`credential`] | `CredentialSource` → `Credential`, without logging a secret |
//! | [`hooks`] | The executor `artm-config` says this crate owes |
//! | [`lifecycle`] | Worktree → profile → sandbox → framed shell, and the teardown rails |
//! | [`driver`] | [`ShellSide`] over `artm-shell`'s async driver (feature `tokio`) |
//!
//! ## Where the seams are
//!
//! One trait is added, [`ShellSide`], and it exists for the reason `artm-pty`
//! has `MockSupervisor` and `artm-shell` replays a recorded transcript: the bugs
//! live in the loop, and a loop that can only be driven by forking bash on a pty
//! inside a bubblewrap sandbox is a loop nobody tests. [`turn`]'s own tests
//! drive the loop over a stub shell and `artm-provider`'s `ReplayProvider`,
//! which is what proved [`turn::drive`] before `artm-agent` depended on it.
//!
//! An end-to-end run — the replay provider, a scripted bash over
//! `MockSupervisor` and `NullSandbox`, asserting the whole state timeline the
//! deleted classifier existed to approximate — is the test this crate still
//! owes; `README.md` says so under *What has never run*.
//!
//! Everything that decides anything is a pure function with no clock of its own:
//! [`Limits::check`], [`FloorQueue`], [`hooks::resolve_argv`],
//! [`settings`]'s conversions, [`lifecycle::teardown_error`]. The caller passes
//! `now`. That is the same discipline `artm-shell`'s core, `artm-sandbox`'s
//! rails and `artm-worktree`'s removal rules follow, and for the same reason.
//!
//! **Nothing here requires `Send`.** artmd runs tokio's current-thread scheduler
//! with a `LocalSet`; the provider's future is `!Send` by construction and so is
//! [`turn::DispatchFuture`].
//!
//! See `SPEC.md` for ADR-0027 (the floor
//! queue), ADR-0028 (what a limit does to a run) and ADR-0029 (the
//! request-timeout conflict), and `README.md` for the honest state of all of
//! it.

pub mod credential;
#[cfg(feature = "tokio")]
pub mod driver;
pub mod facts;
pub mod floor;
pub mod hooks;
pub mod lifecycle;
pub mod limits;
pub mod resume;
pub mod settings;
pub mod state;
pub mod transcript;
pub mod turn;

pub use credential::resolve as resolve_credential;
#[cfg(feature = "tokio")]
pub use driver::DriverShell;
pub use facts::{FACTS_FILE, RunFacts, resumable};
pub use floor::{FloorEffect, FloorQueue, Wait};
pub use hooks::{HookExecutor, HookOutcome, HookRecord, HookVars, Venue};
pub use lifecycle::{
    LaunchedShell, check_teardown, open_control_fifo, plan_shell, prepare_run_dir, run_profile,
    teardown_error, user_home,
};
pub use limits::{LimitStop, Limits, Spent};
pub use resume::{Resumed, resume};
pub use settings::{LeasePolicy, RunSettings, TurnPolicy};
pub use state::{Run, ToolResult};
pub use transcript::{RunTranscript, TRANSCRIPT_FILE, is_sweepable, transcript_path};
pub use turn::{DispatchFuture, Shape, ShellSide, Step, TurnReport, drive, render_outcome, step};
