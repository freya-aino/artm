//! The client/daemon wire protocol.
//!
//! Three decisions shape this crate, each with a consequence worth knowing:
//!
//! - **postcard, not a self-describing format.** The hot payload is cell deltas at
//!   up to 60 Hz, where varint and absent field names win decisively. The cost is
//!   that unknown enum variants cannot be skipped, so *every* additive change must
//!   be gated behind a [`msg::Features`] bit. See [`codec`] and ADR-0004.
//! - **The major version is in the socket path.** An incompatible client fails at
//!   `connect` rather than mis-decoding a frame. See [`handshake`].
//! - **Deltas are lossy, snapshots are authoritative.** Under backpressure the
//!   daemon drops queued deltas and resyncs with a snapshot, so a stalled client
//!   can never grow the daemon's memory or throttle an agent. See [`frame`].
//!
//! The vocabulary here describes artm as the harness: it calls a provider,
//! receives a turn decision, and runs the command itself. The messages that
//! carried the *old* model — a foreign agent CLI driven through a pty, with its
//! state guessed from screen bytes by regex rules — have been removed rather
//! than left to rot. The turn-level messages that will replace them are
//! deliberately **not** specified yet; the bits they will need are reserved.
//! See [`msg::TURN_PROTOCOL_RESERVED`] and ADR-0022 in this crate's `SPEC.md`.

pub mod codec;
pub mod event;
pub mod frame;
pub mod handshake;
pub mod msg;

#[cfg(feature = "json")]
pub use codec::JsonCodec;
pub use codec::{AnyCodec, MessageCodec, PostcardCodec};
pub use event::{Event, EventFilter, Payload, Reason, RunEvent, Subscription, TopicSet};
pub use frame::{
    CHANNEL_CONTROL, Codec, FlushState, FrameFlags, FrameHeader, FrameReader, FrameWriter,
    HEADER_LEN, MAX_PAYLOAD, PushResult,
};
pub use handshake::{
    AGENT_ENV, DEFAULT_SESSION, Negotiated, RUN_DIR_ENV, SESSION_ENV, agent_token, lock_path,
    parse_agent_token, socket_dir, socket_path,
};
pub use msg::{
    AgentClaim, AgentNote, AgentReport, AgentSummary, ClaimedIdentity, ClientCaps, ClientMsg,
    DaemonMsg, DetachReason, ErrorCode, Features, HelloError, LayoutOp, PROTO_MAJOR, PROTO_MINOR,
    PaneSummary, ProbeReport, ProbeVerdict, ProviderStatus, RemovalResult, RunAction, RunTokens,
    ScrollTarget, SessionPath, SessionSnapshot, SessionSummary, TURN_PROTOCOL_RESERVED, TokenCount,
    WorktreeChanged, WorktreeSummary,
};
