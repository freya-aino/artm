//! Model providers behind one trait, and the structured turn decision they
//! return.
//!
//! This is the crate the pivot was for. artm used to launch somebody else's
//! coding agent on a pty and work out what it was doing from the bytes on
//! screen: twenty-four screen rules, a priority order, a debounce window and a
//! flap guard, all to answer one question — *is this agent waiting for me?* It
//! answered it well enough to be useful and never well enough to be trusted,
//! because the question is not answerable from a rendered pane. A line that
//! ends in `? ` might be a prompt. It might be a doctest.
//!
//! artm is the harness now. It calls the model itself, and the model's only way
//! to end a turn is to call one of three tools: `bash`, `ask_user`, `finish`.
//! So the question is no longer inferred. It is a field:
//!
//! ```text
//! bash      -> Decision::Act(TurnIntent::Command)   -> TaskState::Working
//! ask_user  -> Decision::Act(TurnIntent::Question)  -> TaskState::AwaitingInput
//! finish    -> Decision::Act(TurnIntent::Done)      -> TaskState::Finished
//! (nothing) -> Decision::Refused(..)                -> TaskState::Failed
//! ```
//!
//! There is no regex in this crate, and `Confidence::Certain` on an
//! `AwaitingInput` is now an honest claim rather than a hopeful one.
//!
//! ## What the design turns on
//!
//! - **The decision composes with the harness's vocabulary rather than
//!   restating it.** [`Decision::Act`] carries an [`artm_shell::TurnIntent`],
//!   the type artm-shell already dispatches. A second Command/Question/Done
//!   enum would need a conversion in the run loop, and a conversion is where a
//!   fourth variant quietly stops being handled. See ADR-0017 in `SPEC.md`.
//! - **Everything that decides anything is a pure function.** The retry rails
//!   ([`retry::classify`]), the response reading ([`interpret::interpret`]), the
//!   request body ([`anthropic::build_request`]), the SSE state machine
//!   ([`sse`]) — none of them know what a socket is. The async part is the two
//!   dozen lines that wait on one, which is the same seam `artm-shell` draws
//!   and for the same reason: the bugs live in the state machine, and a state
//!   machine over `&[u8]` can be tested exhaustively with no runtime and no
//!   network.
//! - **A provider failure is a `TaskState` with a reason, never a panic.** An
//!   `Err` from [`Provider::turn`] means *artm* is wrong — a missing
//!   credential, an unusable model, a request the API rejected. Everything the
//!   model or the service did comes back as `Ok` with a
//!   [`decision::Refusal`], because that is a fact about a turn and the user
//!   needs to see it in the roster.
//! - **Cost is reported, not estimated.** Every figure in a [`cost::Ledger`]
//!   came out of a response's `usage` object, summed per turn so a run that
//!   changed model is billed at the rates that applied, in integer nanodollars
//!   so a thousand turns add up to what the invoice says.
//! - **The external facts are pinned.** Model ids, prices, context windows,
//!   cache minimums and — most of all — the parameters that are *rejected* live
//!   in [`model`] with the date they were verified, and are asserted in tests.
//!   A wrong model id is a 404 whose message deliberately tells you nothing.
//!
//! ## Where the seams are
//!
//! [`replay::ReplayProvider`] answers from a recording through the real decoder,
//! the real interpreter and the real retry rails. Nothing in this crate's tests
//! touches the network, and nothing needs a fixture server. That is the house
//! pattern — `artm-pty`'s `MockSupervisor`, `artm-shell`'s transcript replay —
//! one layer up.

pub mod anthropic;
pub mod conv;
pub mod cost;
pub mod decision;
pub mod interpret;
pub mod model;
pub mod models;
pub mod openai;
pub mod probe;
pub mod provider;
pub mod replay;
pub mod retry;
pub mod sse;
pub mod transcript;
pub mod vendor;

pub use anthropic::{AnthropicConfig, AnthropicProvider, Credential};
pub use conv::{Conversation, Message, OutputBrief, Role, SystemPrompt, ToolSet};
pub use cost::{Cost, Ledger, TurnSpend, Usage};
pub use decision::{
    Decision, Derivation, Refusal, RefusalKind, StopReason, TurnDecision, confidence_for,
};
pub use interpret::{CallFacts, CommandPolicy, interpret};
pub use model::{Effort, Model, Price, Pricing};
pub use models::{Listing, VendorModels};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use probe::{ProbeOutcome, classify as classify_probe, probe_body};
pub use provider::{Provider, TurnFuture, TurnPrompt};
pub use replay::{Recording, ReplayProvider};
pub use retry::{Attempt, RetryPolicy, WireFailure};
pub use sse::{Assembler, MessagesResponse, SseDecoder, SseEvent};
pub use transcript::{Header, Restored, TRANSCRIPT_VERSION, TranscriptError, Writer};
pub use vendor::{Catalogue, Vendor, Wire};
