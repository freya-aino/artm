//! The message set.
//!
//! One normative rule governs every change here, and it follows from postcard not
//! being self-describing: **a peer receiving an unknown variant tag must return an
//! error, so every new message has to be gated behind a negotiated
//! [`Features`] bit.** A new variant appended without a feature bit will be
//! mis-decoded by an older peer rather than skipped. See
//! this crate's `SPEC.md`.

use artm_core::{ClientId, PaneId, Region, SessionId, Size, WindowId, WorkspaceId, WorktreeId};
use artm_grid::{GridDelta, Snapshot};
use serde::{Deserialize, Serialize};

use crate::event::{Event, Subscription};
use crate::frame::Codec;

/// Incompatible changes bump this, and it appears in the socket path, so an
/// incompatible client fails at `connect` instead of mis-decoding a frame.
pub const PROTO_MAJOR: u16 = 0;

/// Additive changes bump this. Always safe in both directions *provided* the new
/// messages are feature-gated.
///
/// Bumped to 2 by appending [`Reason::ModelAsked`](crate::Reason::ModelAsked),
/// which rides no message of its own and so needs no feature bit: an old client
/// decoding a `StateChanged` whose reason is a tag it has never seen fails on
/// that one event rather than mis-reading it as another reason.
///
/// Bumped to 4 by appending [`ClientMsg::ListSessionPaths`] and
/// [`DaemonMsg::SessionPaths`], both gated on [`Features::SESSION_PATHS`].
///
/// Bumped to 5 by the agent vocabulary: [`ClientMsg::ReportAgentState`],
/// [`ClientMsg::ListAgents`], [`DaemonMsg::AgentList`] and
/// [`ClientMsg::SpawnHarness`], gated on [`Features::AGENT_STATE`] and
/// [`Features::HARNESS_SPAWN`], together with
/// [`Reason::HarnessReported`](crate::Reason::HarnessReported) — which, like
/// `Reason::ModelAsked` before it, rides a field rather than a message and so
/// makes an old peer fail on one event instead of mis-reading it.
///
/// Bumped to 6 by a *removal*, which is the rarer case and the one worth
/// spelling out: `AgentSummary.host` was an `AgentHost` enum distinguishing an
/// agent the daemon drove from a harness in a pane, and the first kind stopped
/// existing when the turn loop became a process of its own. The field is now
/// `harness: Option<String>`. Under postcard this is as breaking as any other
/// shape change — the bytes of a two-variant enum and of an `Option<String>`
/// have nothing in common — so it is a minor bump and not a silent edit.
/// `ProviderStatus.runs_enabled` became `provider_reachable` in the same pass,
/// which costs no bytes at all (a `bool` is a `bool`) but would have been a lie
/// to leave standing.
///
/// Bumped to 7 by the worktree vocabulary: [`ClientMsg::ListWorktrees`],
/// [`ClientMsg::RemoveWorktree`] and [`DaemonMsg::WorktreeList`], gated on
/// [`Features::WORKTREE_ADMIN`] (bit 20). Removal is explicit by design, which
/// is why there is a message for it at all: artm removes a worktree because
/// somebody asked, never as a side effect of killing a session.
///
/// Bumped to 8 by appending [`RunAction::Restart`], gated on
/// [`Features::RUN_RESTART`] (bit 21). It is the first variant gated by the
/// *value of a field* rather than by the identity of a message: a `RunAction`
/// rides [`ClientMsg::RunControl`], which is ungated, so the bit is required
/// exactly when the action is a restart — the mechanism `Attach { passthrough }`
/// has used since bit 5. There is deliberately **no** `Cancel` beside it; this
/// crate's `SPEC.md` records why a second name for `Interrupt` was refused.
///
/// Bumped to 9 by the window vocabulary: [`LayoutOp::NewWindow`],
/// [`LayoutOp::SelectWindow`], [`LayoutOp::CycleWindow`] and
/// [`LayoutOp::CloseWindow`], gated on [`Features::TABS`] (bit 22). Four
/// **appended variants of an existing field's type** rather than four new
/// messages, which makes it the *second* use of the mechanism the bump to 8
/// introduced: see [`LayoutOp`] for the argument, and
/// [`ClientMsg::required_feature`], where the restart's gate and this one now
/// sit side by side.
///
/// Bumped to 10 by [`ClientMsg::ListWorktreeChanges`] and
/// [`DaemonMsg::WorktreeChanges`], gated on [`Features::WORKTREE_CHANGES`]
/// (bit 23). A message of its own rather than a field on [`WorktreeSummary`],
/// and that was the *first* thing tried: under postcard a struct's fields are
/// positional and untagged, so adding one to `WorktreeSummary` changes the
/// bytes of a `WorktreeList` that minor 7 already ships and gates on a bit
/// minor 7 already advertises — an old client would decode the changes as
/// somebody's `in_use_by` and be told nothing was wrong. `SESSION_PATHS` met
/// this exactly, declined exactly this way, and `tests/golden.rs` is what
/// turns the temptation into a build failure.
///
/// Bumped to 11 by [`ClientMsg::CheckedAgentReport`], gated on
/// [`Features::REPORT_RULES`] (bit 24): the same report as
/// [`ClientMsg::ReportAgentState`], plus the three things a report needs before
/// a reporter artm did not write can be believed — a per-source sequence
/// number, an identity the daemon can contradict, and a release. A new message
/// for the oldest reason in this file: [`AgentReport`]'s fields are positional,
/// so a `seq` on it would be read by a peer that advertises
/// [`Features::AGENT_STATE`] as somebody's `confidence`. `AGENT_STATE` is
/// minor 5's and cannot be taken back.
///
/// **Both 9 and 10 were written as 9, and both were right when written.** The
/// minor and the bit are allocated in *merge* order, not in the order branches
/// are started, so "read the current value and add one" is a rule two branches
/// can both follow into the same number. It is not derivable from a base that
/// is about to move: it is assigned centrally, and the bits below carry the
/// same note for the same reason.
///
/// Bumped to 12 by [`DaemonMsg::DetachedBecause`] and [`DetachReason`], gated
/// on [`Features::DETACH_REASON`] (bit 25): a detach that says why it happened,
/// for the two cases where the session went away underneath the attachment
/// rather than the user asking to leave it. **A variant and not a field on
/// [`DaemonMsg::Detached`]**, which was the first thing considered and is the
/// same refusal `WorktreeSummary` and `AgentReport` already record — under
/// postcard a struct variant's fields are positional and untagged, so a
/// `reason` on `Detached` would be decoded by every peer built before minor 12
/// as the start of the *next* message. `Detached` keeps its empty shape
/// forever, and a peer without the bit keeps receiving it.
///
/// Both 12 and bit 25 were **handed out before this branch existed**, which is
/// now the second allocation made that way; see [`Features::REPORT_RULES`].
///
/// Bumped to 13 by [`ClientMsg::ListAgentNotes`] and [`DaemonMsg::AgentNotes`],
/// gated on [`Features::AGENT_NOTES`] (bit 26): what each agent last said about
/// its state, and since when, for a client that attached after it was said.
/// **A message pair and not two fields on [`AgentSummary`]**, for the reason
/// minor 12 gives. Both numbers were taken as the next free ones on the branch
/// that added them, and are to be re-checked against the central allocation
/// when it merges.
///
/// Bumped to 14 by [`ClientMsg::ReportAgentTokens`],
/// [`ClientMsg::ListAgentTokens`] and [`DaemonMsg::AgentTokens`], gated on
/// [`Features::AGENT_TOKENS`] (bit 27): how many tokens each agent has spent,
/// as the harness counts them. Tokens and not money, deliberately -- a price
/// is a per-model, per-vendor table that changes, and the daemon would be one
/// more place to keep it. **A message of its own and not a field on
/// [`AgentReport`]**, for the reason minor 11 gives; and asked for rather than
/// pushed as a `RunEvent`, because a new variant in the event stream is a
/// decode failure at every subscriber that predates it. A client re-asks after
/// a state change, which every turn ends in. Taken as the next free numbers on
/// the branch that added them, like 13.
///
/// Bumped to 15 by [`ClientMsg::SpawnHarnessTask`], gated on
/// [`Features::SPAWN_TASK`] (bit 28): start a harness **and say what it is
/// for**. A message of its own and not a `task` field on
/// [`ClientMsg::SpawnHarness`], which was what was asked for and is the same
/// refusal minor 11 records: `SpawnHarness`'s four fields are positional, a
/// peer advertising [`Features::HARNESS_SPAWN`] promised to decode exactly
/// those four, and a fifth would be read by it as the start of the next
/// message. Bit 28 was handed out centrally; the minor was taken as the next
/// free one on the branch that added it and is to be re-checked when it
/// merges.
///
/// Bumped to 16 by [`ClientMsg::SpawnWith`], gated on
/// [`Features::SPAWN_OPTIONS`] (bit 29): a spawn that says which **option
/// values** the harness runs with -- a model, an effort -- alongside the
/// task. A message of its own for the reason 15 is: `SpawnHarnessTask`'s
/// fields are positional, and a peer advertising `SPAWN_TASK` promised to
/// decode exactly those. Bit 29 was handed out centrally; the minor was taken
/// as the next free one on the branch that added it and is to be re-checked
/// when it merges.
pub const PROTO_MINOR: u16 = 16;

pub const MAGIC: [u8; 4] = *b"ARTM";

bitflags::bitflags! {
    /// Optional capabilities, negotiated as the intersection of both peers'.
    ///
    /// This is the mechanism that makes additive protocol changes safe. Sending a
    /// message whose feature bit the peer did not advertise is a protocol error on
    /// the sender's side, not something to discover from a decode failure.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct Features: u32 {
        const TRUECOLOR     = 1 << 0;
        const MOUSE_SGR     = 1 << 1;
        /// The Kitty keyboard protocol, for unambiguous key reporting.
        const KITTY_KBD     = 1 << 2;
        /// DECSET 2026, so frames can be presented atomically.
        const SYNC_OUTPUT   = 1 << 3;
        /// The peer understands the event stream.
        const EVENTS        = 1 << 4;
        /// The peer can receive raw passthrough bytes alongside deltas.
        const PASSTHROUGH   = 1 << 5;
        /// The peer can request scrollback regions.
        const SCROLLBACK    = 1 << 6;
        /// The peer accepts the JSON debug codec.
        const JSON_CODEC    = 1 << 7;
        // Bits 8..=15 are RESERVED for the turn protocol and must not be
        // allocated to anything else. See [`TURN_PROTOCOL_RESERVED`] and this
        // crate's `SPEC.md`, ADR-0023.
        //
        /// The peer understands [`ClientMsg::CheckProvider`] and
        /// [`DaemonMsg::ProviderStatus`].
        ///
        /// Bit 16: the first allocation from above the reserved range, taken
        /// rather than bit 8 precisely because 8..=15 are promised elsewhere.
        const PROVIDER_CHECK = 1 << 16;
        /// The peer understands [`ClientMsg::ListSessionPaths`] and
        /// [`DaemonMsg::SessionPaths`].
        ///
        /// Bit 17: the next free bit above the reserved range, taken by the
        /// rule [`TURN_PROTOCOL_RESERVED`] states. The paths ride a message of
        /// their own rather than a new field on
        /// [`SessionSummary`] precisely because a new field is as breaking as
        /// an inserted variant under postcard — see this crate's
        /// `tests/golden.rs`.
        const SESSION_PATHS  = 1 << 17;
        /// The peer understands [`ClientMsg::ReportAgentState`],
        /// [`ClientMsg::ListAgents`] and [`DaemonMsg::AgentList`]: a harness
        /// telling the daemon what it is doing, and a client asking what
        /// agents exist.
        ///
        /// Bit 18, and **not** one of the reserved 8..=15: those are the turn
        /// protocol's, and none of these three carries a turn. A state report
        /// is coarse lifecycle with no decision, no tool call and no lease in
        /// it; an inventory is bookkeeping. Run management is ungated today —
        /// [`ClientMsg::SpawnRun`] and [`ClientMsg::RunControl`] require no
        /// bit at all — which is the company this belongs in. See ADR-0036.
        const AGENT_STATE    = 1 << 18;
        /// The peer understands [`ClientMsg::SpawnHarness`].
        ///
        /// A separate bit from [`Self::AGENT_STATE`], bit 19, because the two
        /// halves are not the same kind of thing: reporting and listing are
        /// inert, and spawning runs a command out of this daemon's
        /// configuration. A daemon built to observe and not to start things
        /// withholds exactly this bit, and a bit that a deployment would
        /// plausibly withhold on its own is a bit that earns itself.
        const HARNESS_SPAWN  = 1 << 19;
        /// The peer understands [`ClientMsg::ListWorktrees`],
        /// [`ClientMsg::RemoveWorktree`] and [`DaemonMsg::WorktreeList`].
        ///
        /// Bit 20, and its own bit for the reason `HARNESS_SPAWN` has one:
        /// listing is inert and **removing deletes a directory**. A daemon that
        /// should hand out no removals withholds exactly this, and the asymmetry
        /// is deliberate — there is no separate bit for listing, because a
        /// client that may not remove is still entitled to be told what exists.
        const WORKTREE_ADMIN = 1 << 20;
        /// The peer understands [`RunAction::Restart`].
        ///
        /// Bit 21, and the first bit that gates a **field's value** rather than
        /// a message: a `RunAction` rides [`ClientMsg::RunControl`], which is
        /// ungated and must stay so — interrupting a run has to work against a
        /// peer that offers nothing. So the bit is required exactly when the
        /// action is a restart, which is how [`Self::PASSTHROUGH`] has always
        /// worked for `Attach { passthrough: true }`.
        ///
        /// Its own bit, and specifically **not** [`Self::HARNESS_SPAWN`]'s,
        /// because the two questions are different: `HARNESS_SPAWN` asks
        /// whether this daemon starts configured commands, and this one asks
        /// whether the peer can decode the tag at all. A daemon built before
        /// the tag existed advertises `HARNESS_SPAWN` and would mis-decode a
        /// restart, which is the one failure the negotiation exists to prevent.
        /// A daemon that starts nothing withholds both, and `artmd` refuses a
        /// restart that arrives without `HARNESS_SPAWN` even when this bit was
        /// negotiated — re-running a `[[harness]]` argv is `HARNESS_SPAWN`'s
        /// licence whatever message asked for it.
        const RUN_RESTART    = 1 << 21;
        /// The peer understands the window half of [`LayoutOp`]:
        /// [`LayoutOp::NewWindow`], [`LayoutOp::SelectWindow`],
        /// [`LayoutOp::CycleWindow`] and [`LayoutOp::CloseWindow`].
        ///
        /// Bit 22, because [`Self::RUN_RESTART`] took 21. A bit at all
        /// because the thing it gates is a *variant tag*,
        /// and the rule in ADR-0004 does not care which enum the tag belongs
        /// to: a daemon built before these four existed decodes
        /// `SetLayout { op: CycleWindow { delta: 1 } }` as an error — postcard
        /// cannot skip a tag it does not know — and the client would learn that
        /// its tab key "broke the connection" rather than that this daemon has
        /// no tabs. With the bit, the client knows before it sends, and says
        /// so on the status row.
        ///
        /// Like [`Self::RUN_RESTART`] and [`Self::PASSTHROUGH`] it gates a
        /// field's *value* rather than a message: `SetLayout` itself stays
        /// ungated, because the eight pane ops that were already served must
        /// keep working against a peer that offers nothing. The difference
        /// between the three is only what the field is — a flag, an action, an
        /// op — and the rule is the same one.
        const TABS           = 1 << 22;
        /// The peer understands [`ClientMsg::ListWorktreeChanges`] and
        /// [`DaemonMsg::WorktreeChanges`]: whether an agent has actually done
        /// anything in the worktree it is working in.
        ///
        /// Bit 23, and its own bit rather than a ride on
        /// [`Self::WORKTREE_ADMIN`] for two reasons. The first is mechanical:
        /// minor 7 shipped `WorktreeList` under that bit, so a peer
        /// advertising it has already promised to decode a shape that does not
        /// include this, and the only place a new fact can go is a new
        /// message. The second is a cost. Answering this makes the daemon run
        /// `git status` on a timer, and a deployment that would rather not pay
        /// for that withholds exactly this bit — the listing keeps working and
        /// says nothing about changes, which is precisely what an unknown
        /// looks like everywhere else in this mechanism.
        ///
        /// **It is 23 and not 22, and 22 is not a hole it was keeping clear.**
        /// This bit and [`Self::RUN_RESTART`] were both written as 21, against
        /// the same "allocate the next free bit, lowest first"; `RUN_RESTART`
        /// merged first and kept it. 22 then went to [`Self::TABS`], which was
        /// in flight while this was being renumbered, so 23 was allocated
        /// *before* 22 was taken and the two arrived in the opposite order.
        /// Nothing about that is visible in the final file, which is the whole
        /// problem: a bit value is permanent at 1.0 and a collision compiles
        /// silently — one peer's `WORKTREE_CHANGES` is another's `TABS`. The
        /// rule that comes out of it is **a bit is assigned centrally and never
        /// derived from what looks free in the tree you happen to have**, and
        /// `feature_bits_keep_their_values` is what makes a violation a build
        /// failure rather than a field report.
        const WORKTREE_CHANGES = 1 << 23;
        /// The peer understands [`ClientMsg::CheckedAgentReport`]: a state
        /// report carrying a per-source sequence number, an identity the
        /// daemon is allowed to contradict, and a release.
        ///
        /// **Bit 24, and it was handed out rather than found.** Every bit from
        /// 21 to 23 was written as 21 by a branch that read the tree and took
        /// the next free value, and all three were right locally; this one was
        /// allocated centrally, in merge order, before the branch that uses it
        /// was started. That is the only procedure that works, and the note is
        /// here rather than in a commit message because the commit message is
        /// not what the next allocator reads.
        ///
        /// A bit rather than a ride on [`Self::AGENT_STATE`], although both
        /// gate a report of the same fact. `AGENT_STATE` is minor 5's and
        /// means "I can decode `ReportAgentState`"; a daemon advertising it
        /// promised nothing about checking a sequence number, and a reporter
        /// that cannot tell the two apart would believe its replays were being
        /// dropped by a daemon that is in fact applying every one of them.
        /// What this bit buys the reporter is not a message it may send: it is
        /// the knowledge that the message is being *checked*.
        const REPORT_RULES   = 1 << 24;
        /// The peer understands [`DaemonMsg::DetachedBecause`]: a detach that
        /// names what ended the attachment.
        ///
        /// **Bit 25, handed out centrally like [`Self::REPORT_RULES`] before
        /// the branch that uses it was started.**
        ///
        /// What it gates is a *second* message for something the protocol
        /// already says, which is unusual here and is the whole reason it needs
        /// a bit. [`DaemonMsg::Detached`] is as old as attaching and carries
        /// nothing; a peer that negotiated nothing at all must keep getting it,
        /// because the daemon has to be able to end an attachment against a
        /// client that offers no capabilities. So the reason cannot ride
        /// `Detached` — not as a field, which would renumber nothing but
        /// re-shape the bytes of a message minor 1 already ships, and not as a
        /// replacement, which would leave an older client unable to decode the
        /// end of its own attachment. The daemon therefore sends exactly one of
        /// the two per client, chosen by this bit, and the *fallback is the
        /// informative-free one*: a peer without the bit still learns that it
        /// is detached and still exits cleanly, it simply does not learn why.
        const DETACH_REASON  = 1 << 25;
        /// The peer understands [`ClientMsg::ListAgentNotes`] and
        /// [`DaemonMsg::AgentNotes`].
        ///
        /// Bit 26, the next free one; see [`PROTO_MINOR`] for the caveat on
        /// how it was allocated.
        ///
        /// An event already carries both facts — a `StateChanged`'s timestamp
        /// and its `HarnessReported` detail — so a client attached when the
        /// agent spoke has them. This is for the client that was not: without
        /// it, an agent that asked its question before you attached shows as
        /// waiting with no question, which is the row the sidebar exists to
        /// draw drawn without the one line that makes it actionable.
        const AGENT_NOTES    = 1 << 26;
        /// The peer understands [`ClientMsg::ReportAgentTokens`],
        /// [`ClientMsg::ListAgentTokens`] and [`DaemonMsg::AgentTokens`].
        ///
        /// Bit 27, the next free one; see [`PROTO_MINOR`].
        const AGENT_TOKENS   = 1 << 27;
        /// The peer understands [`ClientMsg::SpawnHarnessTask`]: a harness
        /// started with a task to do.
        ///
        /// **Bit 28, handed out centrally.** Its own bit and not a ride on
        /// [`Self::HARNESS_SPAWN`] because what it gates is a tag that a
        /// daemon advertising `HARNESS_SPAWN` since minor 5 cannot decode.
        /// A client without it can still start a harness; it cannot hand
        /// the harness a task, and says so rather than typing the task into
        /// the agent's pane.
        const SPAWN_TASK     = 1 << 28;
        /// The peer understands [`ClientMsg::SpawnWith`]: a harness started
        /// with option values chosen for this run, and a task if there is one.
        ///
        /// **Bit 29, handed out centrally.** Its own bit because what it
        /// gates is a tag a daemon advertising [`Self::SPAWN_TASK`] cannot
        /// decode. A client without it sends the older spawns when the values
        /// it would send are the harness's own defaults -- which the daemon
        /// applies by itself -- and refuses, saying so, when they are not.
        const SPAWN_OPTIONS  = 1 << 29;
    }
}

/// Bits held back for the turn protocol, which is deliberately unspecified.
///
/// The turn-level messages depend on a turn-decision type and a run state
/// machine that do not exist yet, so specifying them now would mean guessing.
/// The bits they will need are reserved instead, which is the part that *is*
/// knowable today: the negotiation mechanism only works if a peer which does not
/// advertise a bit never sees the messages riding it, and that guarantee is
/// worthless if somebody quietly takes bit 8 for a terminal capability in the
/// meantime.
///
/// Adding one later is mechanical, and the order matters:
///
/// 1. **Append** the variant at the end of its enum. Never insert: postcard
///    encodes a bare discriminant, so an insertion renumbers every variant
///    after it and an old peer decodes the wrong one without erroring.
/// 2. Allocate the **next** free bit from this range, lowest first.
/// 3. Return that bit from `required_feature` for the new variant. Those
///    matches are exhaustive and wildcard-free, so the compiler insists.
/// 4. Add a golden pinning the new tag and the new bit value.
/// 5. Bump [`PROTO_MINOR`], and add its row to `minor_history` in
///    `tests/golden.rs`. Never renumber anything that already exists.
///
/// `the_turn_protocols_reserved_bits_are_still_unallocated` fails the day one of
/// these is taken, so whoever takes it has to read this list first.
pub const TURN_PROTOCOL_RESERVED: u32 = 0xff00;

impl Features {
    /// What this build of the client supports.
    #[must_use]
    pub const fn client_default() -> Self {
        Self::TRUECOLOR
            .union(Self::MOUSE_SGR)
            .union(Self::SYNC_OUTPUT)
            .union(Self::EVENTS)
            .union(Self::SCROLLBACK)
            .union(Self::PROVIDER_CHECK)
            .union(Self::SESSION_PATHS)
            .union(Self::AGENT_STATE)
            .union(Self::HARNESS_SPAWN)
            .union(Self::WORKTREE_ADMIN)
            .union(Self::RUN_RESTART)
            .union(Self::TABS)
            .union(Self::WORKTREE_CHANGES)
            .union(Self::REPORT_RULES)
            .union(Self::DETACH_REASON)
            .union(Self::AGENT_NOTES)
            .union(Self::AGENT_TOKENS)
            .union(Self::SPAWN_TASK)
            .union(Self::SPAWN_OPTIONS)
    }

    /// What this build of the daemon supports.
    #[must_use]
    pub const fn daemon_default() -> Self {
        Self::TRUECOLOR
            .union(Self::MOUSE_SGR)
            .union(Self::KITTY_KBD)
            .union(Self::SYNC_OUTPUT)
            .union(Self::EVENTS)
            .union(Self::PASSTHROUGH)
            .union(Self::SCROLLBACK)
            .union(Self::JSON_CODEC)
            .union(Self::PROVIDER_CHECK)
            .union(Self::SESSION_PATHS)
            .union(Self::AGENT_STATE)
            .union(Self::HARNESS_SPAWN)
            .union(Self::WORKTREE_ADMIN)
            .union(Self::RUN_RESTART)
            .union(Self::TABS)
            .union(Self::WORKTREE_CHANGES)
            .union(Self::REPORT_RULES)
            .union(Self::DETACH_REASON)
            .union(Self::AGENT_NOTES)
            .union(Self::AGENT_TOKENS)
            .union(Self::SPAWN_TASK)
            .union(Self::SPAWN_OPTIONS)
    }
}

/// What a client's terminal can do, sent at attach.
///
/// Negotiated rather than sniffed from `$TERM`, because artm is routinely run
/// inside ssh inside another multiplexer, where `$TERM` says little.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCaps {
    pub size: Size,
    pub truecolor: bool,
    pub sync_output: bool,
    pub kitty_kbd: bool,
    pub mouse: bool,
}

impl ClientCaps {
    #[must_use]
    pub const fn minimal(size: Size) -> Self {
        Self { size, truecolor: false, sync_output: false, kitty_kbd: false, mouse: false }
    }
}

/// How far to scroll a pane's view.
///
/// Every variant is relative to **this client's** position in that pane, which
/// the daemon keeps per client: two clients attached to one session scroll
/// independently and neither moves the pane. The answer is a
/// [`DaemonMsg::Snapshot`] whose region says where the view actually landed,
/// because every target is clamped to the history the pane still retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollTarget {
    /// Negative is into scrollback. `Lines(0)` is a re-read of the window
    /// where the view already is, which is how a client refreshes a scrolled
    /// view after the pane printed something underneath it.
    Lines(i32),
    /// Pages of this pane's own height. Negative is into scrollback.
    Pages(i32),
    /// Back to the live viewport.
    Bottom,
    /// The oldest retained line.
    Top,
    /// An absolute row, negative indexing scrollback. The row named becomes
    /// the **top** row of the view.
    Row(i64),
}

/// A layout change, to the window [`ClientMsg::SetLayout`] names.
///
/// ## Why the tabs live here and not in a message family of their own
///
/// A window *is* the unit this enum has always been addressed to:
/// `SetLayout { window, op }` names a window and then says what to do inside
/// it, and every one of the first eight ops is an operation on that window's
/// layout tree. Creating a window, selecting one and closing one are
/// operations on the same object at the same granularity — they are what the
/// `window` field is *for* — so a parallel `WindowOp`/`SetWindow` family would
/// have been a second message with the same addressing, the same access check
/// (the window must be in the session this client is attached to), the same
/// rebuild-and-resize tail in the daemon, and one more place for the two to
/// disagree about what "the window does not exist" means. The last four
/// variants below cost four tags; a second family would have cost a message
/// pair, a second feature bit and a second code path.
///
/// Three of them take their target from `SetLayout`'s own `window` field
/// rather than carrying one: `SelectWindow` and `CloseWindow` act on the
/// window named there, and `NewWindow` only needs it to prove the asker knows
/// a window of this session. A `window` inside the op as well would be a
/// second answer to a question the message has already answered, and the
/// daemon would have to decide which one wins.
///
/// **Appending here is as much a wire change as appending to `ClientMsg`** —
/// a tag is a tag — so the four are gated on [`Features::TABS`]. See
/// [`ClientMsg::required_feature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutOp {
    Split {
        pane: PaneId,
        dir: artm_core::Dir,
    },
    Close {
        pane: PaneId,
    },
    Focus {
        pane: PaneId,
    },
    FocusDir {
        dir: artm_core::Dir,
    },
    Resize {
        pane: PaneId,
        dir: artm_core::Dir,
        delta: i16,
    },
    Swap {
        a: PaneId,
        b: PaneId,
    },
    Zoom {
        pane: PaneId,
        on: bool,
    },
    Equalize,
    /// Add a window to this session, with one pane and a shell in it, and make
    /// it the active one.
    ///
    /// The new window becomes active because a tab you cannot see is
    /// indistinguishable from a tab that was not created; `SelectWindow` is
    /// there for the other intent.
    NewWindow,
    /// Make the window `SetLayout` names the session's active one.
    SelectWindow,
    /// Move the active window along the session's tab order, wrapping.
    ///
    /// `delta` is signed and counted in tabs: `1` is the next one, `-1` the
    /// previous, `3` is `3 <Tab>`. The daemon does the arithmetic because the
    /// daemon owns the order — "next" is a position in a list the client only
    /// infers from the window ids in its snapshot, and a client that computed
    /// the target itself would send a stale id the moment another client added
    /// a tab.
    CycleWindow {
        delta: i16,
    },
    /// Close the window `SetLayout` names, and every pane in it.
    ///
    /// Refused for a session's **last** window, which is the same rule, and the
    /// same refusal, as closing the last pane of the last window: a session
    /// with nothing in it is not a state artm has a screen for, and a layout op
    /// never destroys a session. `KillSession` does that, and says so.
    CloseWindow,
}

impl LayoutOp {
    /// The feature bit this op requires, if any.
    ///
    /// Exhaustive and wildcard-free for the reason
    /// [`ClientMsg::required_feature`] is: a `_ => None` arm would class the
    /// next appended op as ungated, and the failure would be a decode error at
    /// an old daemon rather than anything a reader could act on.
    #[must_use]
    pub const fn required_feature(&self) -> Option<Features> {
        match self {
            Self::NewWindow | Self::SelectWindow | Self::CycleWindow { .. } | Self::CloseWindow => {
                Some(Features::TABS)
            }
            Self::Split { .. }
            | Self::Close { .. }
            | Self::Focus { .. }
            | Self::FocusDir { .. }
            | Self::Resize { .. }
            | Self::Swap { .. }
            | Self::Zoom { .. }
            | Self::Equalize => None,
        }
    }

    /// Whether this op is about windows rather than about the panes in one.
    #[must_use]
    pub const fn is_window_op(&self) -> bool {
        self.required_feature().is_some()
    }
}

/// What to do to a run.
///
/// The two signalling rungs name a position on `artm_shell::InterruptLevel`'s
/// ladder rather than a signal number, because which signal is right depends on
/// what the run's shell is doing. The gentle rungs are control bytes the
/// terminal driver delivers to the foreground process group only, which is what
/// lets an interrupt kill a command without killing the shell it ran in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAction {
    /// The first rung: `^C` to whatever the run's shell is running right now.
    /// The shell survives, so the run can take another turn.
    Interrupt,
    /// Escalate to the end of the ladder. Nothing survives, including any
    /// chance of a clean prompt, so the run is over.
    Kill,
    /// Rename a run in the roster. The only one of the three that is not an
    /// interrupt.
    SetLabel { label: String },
    /// End this run and start the same harness again in the same pane, with
    /// the same label and the same worktree.
    ///
    /// **Appended**, and gated on [`Features::RUN_RESTART`] — the first action
    /// whose *value* carries a feature bit, because [`ClientMsg::RunControl`]
    /// itself is ungated and must stay so. An older daemon cannot skip tag 3
    /// any more than it could skip an unknown message, so the bit is what keeps
    /// it from ever seeing one.
    ///
    /// Three things are deliberately *not* new: the pane, the worktree and the
    /// command. The pane is reused because a restart is meant to replace what
    /// you are looking at rather than add to it; the worktree is reused because
    /// the work is in it and artm removes a worktree only when asked
    /// ([`ClientMsg::RemoveWorktree`]); and the command comes from the
    /// `[[harness]]` entry the run was started from, so a client still cannot
    /// hand a daemon an argv. An agent artm did not start has no such entry,
    /// and a restart of one is refused rather than guessed at.
    ///
    /// The new run gets a **new** [`artm_core::RunId`]: this is a second run,
    /// not the first one resumed, and a run id is never reused.
    Restart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub name: String,
    pub workspace: WorkspaceId,
    pub worktree: Option<WorktreeId>,
    pub panes: u32,
    pub windows: u32,
    pub attached: u32,
    /// Per-state counts, for the status bar's `●2 ◐1 ✓3`.
    pub run_states: Vec<(artm_core::TaskState, u32)>,
    pub created_ms: u64,
    pub last_activity_ms: u64,
    /// Resident bytes of grids and scrollback, for `artm ls --mem`.
    pub memory_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSummary {
    pub id: PaneId,
    pub window: WindowId,
    pub title: String,
    pub size: Size,
    pub rect: artm_core::Rect,
    pub run: Option<artm_core::RunId>,
    pub state: Option<artm_core::TaskState>,
    pub exited: Option<i32>,
}

/// Enough to draw a session without any further requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub summary: SessionSummary,
    pub panes: Vec<PaneSummary>,
    pub focus: PaneId,
    pub active_window: WindowId,
}

/// What a daemon would use for a run, and whether it works.
///
/// The answer to `artm provider check`, and it is the *daemon's* answer on
/// purpose: a credential is resolved in the daemon's own environment — an
/// environment variable of its process, a file it can read, a command it can
/// run — so a client that resolved one locally would be answering a question
/// nobody asked. The daemon is also the only peer that knows whether runs are
/// enabled at all.
///
/// Nothing here is a secret. [`Self::credential_source`] names where the
/// credential is read from and [`Self::credential`] describes the resolved
/// value's form and length, which is what distinguishes a truncated paste from
/// a revoked key without putting either on a screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    /// `provider.kind`, as configured.
    pub kind: String,
    pub model: String,
    pub effort: String,
    /// The endpoint a turn would call.
    pub endpoint: String,
    /// Where the credential is read from, e.g. `environment variable
    /// $ANTHROPIC_API_KEY`.
    pub credential_source: String,
    /// The resolved credential's form and length. `None` when it did not
    /// resolve, and then [`Self::credential_error`] says why.
    pub credential: Option<String>,
    pub credential_error: Option<String>,
    /// Whether this daemon can reach a provider at all. False under
    /// `artmd --no-provider`, where everything above is still worth reporting.
    ///
    /// It says nothing about whether an agent can run: an agent is a process
    /// with its own credential, and this daemon only ever spawns it.
    pub provider_reachable: bool,
    /// The result of reaching the endpoint, when one was asked for.
    pub probe: Option<ProbeReport>,
}

/// What one probe request found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub verdict: ProbeVerdict,
    /// The sentence the provider crate wrote for this verdict.
    pub detail: String,
    pub latency_ms: u64,
}

/// A probe's verdict.
///
/// `Accepted` is the only one that proves anything: see
/// [`Self::is_proven`]. The others are four different places to look, which is
/// why this is not a boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeVerdict {
    /// The endpoint authenticated the credential and knows the model.
    Accepted,
    /// The endpoint answered but has no token counter, so the credential was
    /// not checked. Expected of a gateway.
    NotImplemented,
    /// The credential was refused.
    Unauthorized,
    /// The model id was refused.
    ModelRejected,
    /// No answer, or an answer nothing could be read from.
    Unreachable,
}

impl ProbeVerdict {
    /// Whether the configuration is now known to work.
    #[must_use]
    pub const fn is_proven(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// Why a handshake was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelloError {
    BadMagic,
    /// Should be unreachable in practice, since `proto_major` is in the socket
    /// path — but checked anyway rather than trusted.
    MajorMismatch {
        daemon: u16,
        client: u16,
    },
    UnsupportedCodec {
        codec: Codec,
    },
    /// `SO_PEERCRED` said this connection belongs to another user.
    Unauthorized,
    ServerShuttingDown,
}

/// A machine-readable error code, so scripts do not parse English.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    AlreadyExists,
    InvalidRequest,
    /// The sender used a message whose feature bit was not negotiated.
    FeatureNotNegotiated,
    /// A safety rule refused a destructive operation.
    Refused,
    Internal,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        magic: [u8; 4],
        proto_major: u16,
        proto_minor: u16,
        codec: Codec,
        client_version: String,
        features: Features,
    },
    Ping {
        token: u64,
    },

    ListSessions,
    CreateSession {
        name: Option<String>,
        cwd: Option<String>,
        size: Size,
        /// Create a worktree for this branch and run the session in it.
        branch: Option<String>,
        from_ref: Option<String>,
    },
    Attach {
        session: Option<SessionId>,
        caps: ClientCaps,
        /// Also forward raw PTY bytes. The escape hatch for a pane running
        /// something artm's emulator does not fully implement, and the mechanism
        /// behind the differential test harness.
        passthrough: bool,
    },
    Detach,
    KillSession {
        session: SessionId,
    },
    KillServer,

    Input {
        pane: PaneId,
        bytes: Vec<u8>,
    },
    Resize {
        size: Size,
    },
    SetLayout {
        window: WindowId,
        op: LayoutOp,
    },
    /// Move this client's view of a pane, and be sent what it now shows.
    ///
    /// Answered with [`DaemonMsg::Snapshot`]. The position is per client and
    /// per pane and lives on the daemon, so the pane itself never moves and a
    /// second client attached to the same session is unaffected.
    Scroll {
        pane: PaneId,
        to: ScrollTarget,
    },
    /// Ask for one region of a pane outright, without moving this client's
    /// view.
    ///
    /// A region whose `top` is zero or more is the live viewport and is what a
    /// resync asks for. A region whose `top` is negative is a window of
    /// scrollback, bounded by
    /// [`artm_grid::MAX_WINDOW_ROWS`] and by what
    /// the pane retains; the reply's own region says what that turned out to
    /// be.
    RequestSnapshot {
        pane: PaneId,
        region: Region,
    },

    Subscribe(Subscription),
    Unsubscribe,

    /// Start a run: a pane, a shell, and an objective for the model.
    ///
    /// There is no harness to name and no argv to pass through any more — artm
    /// *is* the harness, and the provider, model and per-run ceilings come from
    /// the resolved config's `[provider]` and `[run]` sections rather than from
    /// the client. Per-run overrides will want new fields, and under postcard a
    /// new field is exactly as breaking as an inserted variant, so they will
    /// arrive as a second variant gated on a reserved bit rather than by
    /// growing this one. See [`TURN_PROTOCOL_RESERVED`].
    SpawnRun {
        session: SessionId,
        pane: Option<PaneId>,
        /// What the run is for. Required, because artm has to send the model
        /// something: a run with no objective is not a run.
        prompt: String,
        label: Option<String>,
    },
    RunControl {
        run: artm_core::RunId,
        action: RunAction,
    },
    /// Report what this daemon would use for a run, and optionally reach the
    /// provider to prove it.
    ///
    /// Appended rather than inserted, and gated on
    /// [`Features::PROVIDER_CHECK`], per [`TURN_PROTOCOL_RESERVED`]'s rule.
    CheckProvider {
        /// Make one request to the provider. Free and unmetered — it is a token
        /// count, not a turn — but it does reach the network, so it is asked
        /// for rather than assumed.
        probe: bool,
    },
    /// Block until a run reaches a state, for scripting. The daemon answers with
    /// `WaitResult`.
    Wait {
        run: Option<artm_core::RunId>,
        label: Option<String>,
        state: Option<artm_core::TaskState>,
        timeout_ms: Option<u64>,
    },
    /// Where each session's work is: the directory it was created in.
    ///
    /// Its own message rather than a field on [`SessionSummary`], and
    /// appended rather than inserted, per [`TURN_PROTOCOL_RESERVED`]'s rule.
    /// The client asks for this to label a session by its folder — the one
    /// name a person recognises a project by — which `SessionSummary::name`
    /// cannot carry, because a session may be named anything.
    ///
    /// Answered with [`DaemonMsg::SessionPaths`]. Sent fire-and-forget by an
    /// attached client, which is why the answer is a whole list rather than
    /// one session's path: a reply the client did not block for has to make
    /// sense whenever it arrives, and a list is idempotent where a single
    /// answer keyed on a request would not be.
    ListSessionPaths,

    /// What a harness says about the agent it is running.
    ///
    /// Sent by a short-lived client **inside the pane the agent occupies** —
    /// `artm agent waiting`, or the harness itself — not by the attached
    /// multiplexer. The daemon turns it into the same
    /// [`RunEvent::StateChanged`](crate::RunEvent::StateChanged) a run of its
    /// own would produce, so one event stream describes every agent whatever
    /// harness it belongs to.
    ///
    /// `token` is [`crate::handshake::AGENT_ENV`]'s value, which the daemon
    /// minted and exported into the pane. A bare [`PaneId`] would still not
    /// do, though the reason narrowed: pane ids used to come from a slot map
    /// per session, so the first pane of every session had the same one, and
    /// they now come from one allocator and name one pane each. What is left
    /// is that this message arrives from a client attached to nothing, so
    /// nothing scopes the lookup — the token names the **session** as well,
    /// which is what the daemon checks the pane against, and the client never
    /// does arithmetic on it.
    ReportAgentState {
        token: String,
        report: AgentReport,
    },
    /// Every agent this daemon knows of, in every session.
    ///
    /// Answered with [`DaemonMsg::AgentList`], and asked for the same reason
    /// [`Self::ListSessionPaths`] is: a `RunEvent` names a run and a pane but
    /// not the session they are in, so a client drawing a tree of projects and
    /// their agents cannot attribute a run from the event stream alone.
    ListAgents,
    /// Start a configured harness in a new pane of this session.
    ///
    /// The harness is named, not described: the command comes from this
    /// daemon's own configuration (`[[harness]]`), because a client that could
    /// hand over an argv would be a remote execution service rather than a
    /// multiplexer. See ADR-0036.
    ///
    /// The new pane is **not** focused. "Into the background" is what this
    /// message means, and the agent becomes visible through the event stream
    /// the asking client is already subscribed to.
    SpawnHarness {
        session: SessionId,
        /// A `[[harness]]` entry's `name`.
        harness: String,
        label: Option<String>,
        /// Create a worktree on this branch for the agent to work in,
        /// overriding the harness's own default.
        branch: Option<String>,
    },
    /// Every worktree this daemon made or adopted.
    ///
    /// Answered with [`DaemonMsg::WorktreeList`]. A listing exists because
    /// removal takes an id: a user cannot ask for what they cannot see, and a
    /// path is not an identity — two branches of the same repository have
    /// different paths that differ by one component.
    ListWorktrees,
    /// Remove one worktree, if every rail agrees.
    ///
    /// Explicit by design. artm removes a worktree **because somebody asked**,
    /// never as a side effect of killing a session or of an agent exiting: a
    /// kill is a routine keystroke, and an agent that exited is often exactly
    /// the one whose work has not been looked at yet. The rails in
    /// [artm-worktree](../../artm-worktree/SPEC.md) answer, and a refusal
    /// carries **every** reason rather than the first.
    RemoveWorktree {
        worktree: WorktreeId,
        /// Remove one artm did not create. The safety rails still apply; this
        /// relaxes only the origin rule, and it exists because a user who
        /// adopted a worktree into artm may also want it gone.
        include_adopted: bool,
    },
    /// Which worktrees have something in them that an agent put there.
    ///
    /// Answered with [`DaemonMsg::WorktreeChanges`]. This is a **poll**: git
    /// pushes nothing, so there is no event that could carry it, and the
    /// client asks on its own slow timer while somebody is looking at a
    /// sidebar. Asking more often does not make the answer fresher — the
    /// daemon samples git on a debounce of its own and this message reads
    /// whatever the last sample said.
    ListWorktreeChanges,

    /// What a harness says about its agent, with the three rules that let a
    /// reporter artm did not write be believed.
    ///
    /// Everything [`Self::ReportAgentState`] carries, and four things it
    /// cannot: who is speaking, where in that speaker's order this report
    /// falls, what the speaker believes it is, and whether it is speaking at
    /// all any more. A separate message and not four fields on
    /// [`AgentReport`], because a postcard struct's fields are positional: a
    /// peer that advertises [`Features::AGENT_STATE`] promised to decode the
    /// four-field `AgentReport` of minor 5, and a fifth field would be read as
    /// the next one along rather than skipped.
    ///
    /// **The defences are checked, not merely declared.** The daemon drops a
    /// report whose `seq` does not exceed the highest it has accepted from
    /// this `source`, refuses one whose `identity` contradicts the pane it
    /// launched, and refuses a state from a reporter its `[[harness]]` entry
    /// licensed to name only the run. ADR-0045 in this crate's `SPEC.md`
    /// argues all four.
    CheckedAgentReport {
        /// [`crate::handshake::AGENT_ENV`]'s value, as
        /// [`Self::ReportAgentState`] takes it, and addressing rather than
        /// authority for the same reason.
        token: String,
        /// Which reporter is speaking.
        ///
        /// The sequence window is per-source and never global, because two
        /// shims reporting on one agent must not be able to silence each other
        /// by racing: whichever lost the race would be behind the other's
        /// number for ever. An empty string is a legal source and means the
        /// shared clock window — see [`Self::CheckedAgentReport::seq`].
        source: String,
        /// Where this report falls in `source`'s order.
        ///
        /// Strictly increasing within a source, and the daemon's only
        /// requirement. Whether it is a counter the reporter keeps or a
        /// reading of a clock is the reporter's business: `artm agent report`
        /// sends milliseconds since the epoch, because it is a fresh process
        /// every time and a clock is the one counter every process can read
        /// the same way.
        seq: u64,
        /// What the reporter believes it is speaking for, for the daemon to
        /// contradict. Both fields are `None` in a report that claims nothing,
        /// which is the common case and contradicts nothing.
        identity: ClaimedIdentity,
        /// A state, or a release.
        says: AgentClaim,
    },

    /// What every agent last said about its state, and since when.
    ///
    /// Answered with [`DaemonMsg::AgentNotes`]. Asked once, beside
    /// [`Self::ListAgents`], by a client that has just attached: from then on
    /// the event stream carries the same facts as they happen.
    ListAgentNotes,

    /// How many tokens the agent in this pane has spent so far, in total.
    ///
    /// Sent by a harness that counts them -- artm's own does, before each
    /// state report, on the same connection -- and answered with
    /// [`DaemonMsg::AgentTokens`] holding the one run it was recorded
    /// against. Totals and not increments, so a report that is lost costs
    /// nothing the next one does not repair.
    ReportAgentTokens {
        token: String,
        tokens: TokenCount,
    },
    /// How many tokens every agent has reported spending.
    ///
    /// Answered with [`DaemonMsg::AgentTokens`]. Asked at attach, and again
    /// after a state change, since every turn ends in one.
    ListAgentTokens,

    /// [`Self::SpawnHarness`], with a task for the agent to start on.
    ///
    /// The task is **text, not an argv**: the daemon puts it into the
    /// harness's own `task_args` template from its own configuration, as one
    /// argument, with no shell anywhere — so a task cannot add a flag, and
    /// the configuration still decides what runs. A harness with no
    /// `task_args` cannot take a task, and the daemon refuses rather than
    /// typing the text into the pane, where it would be keystrokes into a
    /// program nobody has seen start.
    ///
    /// With no `label`, the run is labelled from the task's first few words.
    /// The new pane is not focused, exactly as for `SpawnHarness`.
    ///
    /// A message of its own rather than a field on `SpawnHarness`; see
    /// [`PROTO_MINOR`]'s note on minor 15.
    SpawnHarnessTask {
        session: SessionId,
        /// A `[[harness]]` entry's `name`.
        harness: String,
        label: Option<String>,
        /// As [`Self::SpawnHarness`]'s.
        branch: Option<String>,
        /// What the agent is for. Never empty: a spawn with no task is
        /// `SpawnHarness`, which every peer since minor 5 understands.
        task: String,
    },

    /// Start a harness with option values chosen for this run, and a task if
    /// there is one.
    ///
    /// `options` are `(name, value)` pairs, each naming one of the harness's
    /// own declared options: the value is **text, not an argv**, substituted
    /// by the daemon into the option's `args` from its own configuration as
    /// one argument. The daemon applies the harness's defaults first and lays
    /// these over them, and refuses -- [`ErrorCode::Refused`], before any
    /// worktree, pane or run exists -- an option the harness does not
    /// declare or a value outside its `choices`. A client sends the whole
    /// resolved set; a preset is resolved on the client, and the daemon never
    /// sees its name.
    ///
    /// Otherwise [`Self::SpawnHarnessTask`]: no label means one made from the
    /// task, and the new pane is not focused. A message of its own; see
    /// [`PROTO_MINOR`]'s note on minor 16.
    SpawnWith {
        session: SessionId,
        /// A `[[harness]]` entry's `name`.
        harness: String,
        label: Option<String>,
        /// As [`Self::SpawnHarness`]'s.
        branch: Option<String>,
        /// What the agent is for, or `None` to start it with no task.
        task: Option<String>,
        /// Option values by name, in any order: the argv takes them in the
        /// order of their names.
        options: Vec<(String, String)>,
    },
}

/// Tokens an agent has spent, as its harness counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenCount {
    /// Every prompt token, the cached ones included: what the model read.
    pub input: u64,
    /// How many of `input` were served from the vendor's cache.
    pub cached: u64,
    /// What the model wrote.
    pub output: u64,
}

/// One agent's [`TokenCount`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTokens {
    pub run: artm_core::RunId,
    pub tokens: TokenCount,
}

/// What a reporter claims to be, so that the daemon can disagree.
///
/// artm **launched** the agent, so the pid it forked and the `[[harness]]`
/// entry it started are facts rather than readings, and a claim that
/// contradicts one of them is refused with both named rather than merged. The
/// reporter is not being audited for honesty — a same-user process could type
/// into the pane instead — it is being caught being *wrong*: a shim with the
/// right idea of itself and the wrong idea of which pane it is in is the
/// failure this field exists to name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClaimedIdentity {
    /// The `[[harness]]` entry the reporter believes it is speaking for.
    pub harness: Option<String>,
    /// The pid of the process the reporter believes it is speaking for — the
    /// agent, never the reporter. `artm agent report` never fills this in
    /// from `getpid`, because the process running it is a child of the agent
    /// and not the agent.
    pub pid: Option<u32>,
}

/// A report, or the end of one reporter's claim on a run.
///
/// Two variants and no third. A release is **not** a state: a reporter that
/// has stopped speaking has not observed an agent that stopped working, and
/// sending `TaskState::Unknown` to mean "ignore me" would make a reporter's
/// departure indistinguishable from its judgement. Falling silent says neither
/// — it is what a crashed shim and a finished one both look like.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentClaim {
    /// The same four fields [`ClientMsg::ReportAgentState`] carries.
    State(AgentReport),
    /// This reporter is no longer speaking for this run.
    Release,
}

/// What a harness reports about its agent.
///
/// Four fields, and the two that are not the state are the ones that keep this
/// honest. `confidence` is the harness saying how it knows: a harness that was
/// *told* by its model reports [`artm_core::Confidence::Certain`], and a shim
/// that inferred the state from its CLI's output reports
/// [`artm_core::Confidence::Medium`], so the rule that an uncertain state never
/// renders like a certain one survives the trip. There is no `urgency` field:
/// the daemon derives urgency from the state, and a field nothing reads is the
/// defect that gets read later as if it meant something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReport {
    pub state: artm_core::TaskState,
    pub confidence: artm_core::Confidence,
    /// What it is waiting on, for the line the user reads. Never parsed.
    pub note: Option<String>,
    /// A name for the agent, if the harness has one and the user set none.
    pub label: Option<String>,
}

/// One agent, as the inventory describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub session: SessionId,
    pub pane: PaneId,
    pub run: artm_core::RunId,
    pub label: Option<String>,
    /// The `[[harness]]` entry this agent was started from, and `None` for one
    /// artm did not start — somebody ran it in a pane by hand, and artm learnt
    /// of it when it reported.
    ///
    /// It is a name for a line that has room for it, never a permission: every
    /// agent is a child process in a pane's pty, so every agent reads what you
    /// type. There used to be an `AgentHost` here because an agent could also
    /// be the daemon's own turn loop, rendering into a pane with no pty; that
    /// kind of agent no longer exists
    /// ([ADR-0038](../../artm-agent/SPEC.md#adr-0038--the-harness-is-a-process-and-its-interface-is-a-chat)).
    pub harness: Option<String>,
    pub state: artm_core::TaskState,
    pub confidence: artm_core::Confidence,
    pub exit_code: Option<i32>,
    pub worktree: Option<WorktreeId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMsg {
    HelloOk {
        proto_major: u16,
        proto_minor: u16,
        /// The intersection of both peers' features. Only these may be used.
        features: Features,
        daemon_version: String,
        client_id: ClientId,
    },
    HelloErr {
        reason: HelloError,
    },
    Pong {
        token: u64,
    },

    SessionList(Vec<SessionSummary>),
    Attached {
        session: Box<SessionSnapshot>,
        /// Increments whenever the daemon's view is rebuilt. A delta carrying a
        /// stale epoch is discarded rather than applied to the wrong layout.
        epoch: u64,
    },
    Detached,

    /// One batch per frame tick, computed from current grid state rather than
    /// queued per write. That is what bounds socket traffic no matter how fast an
    /// agent produces output.
    FrameDelta {
        epoch: u64,
        panes: Vec<(PaneId, GridDelta)>,
        focus: PaneId,
    },
    /// Authoritative state, sent on attach, after any delta loss, and in
    /// answer to a [`ClientMsg::Scroll`] or [`ClientMsg::RequestSnapshot`].
    ///
    /// **This is also the message that carries scrollback**, and it needed no
    /// new variant to do it: `Snapshot::region` is an
    /// [`artm_core::Region`], whose `top` has been able to name a row above the
    /// viewport since the first commit. A region whose `top` is negative is a
    /// window of history; a region whose `top` is zero or more is the live
    /// viewport. The receiving client tells them apart by the sign, which is
    /// why no [`Features`] bit was spent on it either — [`Features::SCROLLBACK`]
    /// already gates both requests and this reply, and a daemon that withholds
    /// the bit still answers nothing it used to answer differently.
    ///
    /// The region is always **what was served**, never what was asked for: the
    /// daemon bounds a window by
    /// [`artm_grid::MAX_WINDOW_ROWS`] and by what
    /// the pane still retains, so a client learns how much history there was by
    /// reading the region it got back.
    Snapshot {
        pane: PaneId,
        grid: Box<Snapshot>,
    },
    /// Raw PTY bytes, only when `passthrough` was requested and negotiated.
    Passthrough {
        pane: PaneId,
        bytes: Vec<u8>,
    },

    PaneTitle {
        pane: PaneId,
        title: String,
    },
    PaneBell {
        pane: PaneId,
    },
    PaneExit {
        pane: PaneId,
        code: Option<i32>,
        signal: Option<i32>,
    },

    /// Several events at once, batched by the subscription's `coalesce_ms`.
    Events(Vec<Event>),

    WaitResult {
        run: artm_core::RunId,
        state: artm_core::TaskState,
        code: Option<i32>,
        /// True when the wait hit its timeout; the client exits 124.
        timed_out: bool,
    },

    /// The answer to [`ClientMsg::CheckProvider`].
    ProviderStatus(Box<ProviderStatus>),

    Error {
        code: ErrorCode,
        text: String,
    },

    /// The answer to [`ClientMsg::ListSessionPaths`].
    ///
    /// Every session the daemon holds, not only the ones the asker is attached
    /// to: the client draws them all in its spaces pane. A session whose
    /// directory the daemon cannot name is simply absent from the list rather
    /// than present with an empty path.
    SessionPaths(Vec<SessionPath>),

    /// The answer to [`ClientMsg::ListAgents`]: every agent, in every session.
    AgentList(Vec<AgentSummary>),

    /// The answer to [`ClientMsg::ListWorktrees`], and to
    /// [`ClientMsg::RemoveWorktree`].
    ///
    /// One message for both because a removal's useful answer *is* a listing:
    /// what is left, plus what happened to the one that was asked about. A
    /// client that removed and then listed would be asking two questions to
    /// learn one thing, and the second answer could already be stale.
    WorktreeList {
        worktrees: Vec<WorktreeSummary>,
        /// Present only in answer to a removal. `refusals` empty means it was
        /// removed; otherwise it carries **every** reason it was not, because
        /// the rails compute all of them and reporting one would send the user
        /// round the loop again.
        removal: Option<RemovalResult>,
    },

    /// The answer to [`ClientMsg::ListWorktreeChanges`].
    ///
    /// **A worktree whose status has not been sampled is absent from this
    /// list, and absence is the only way to say "unknown".** A sampled
    /// worktree with nothing in it is present with zeros, which is a different
    /// fact and renders differently: a client draws nothing for an unknown and
    /// nothing for a clean one, but it must never *jump* to either, and only
    /// the present-with-zeros case can be ruled out with confidence.
    /// [`SessionPaths`](Self::SessionPaths) omits a session whose directory
    /// the daemon cannot name for the same reason.
    WorktreeChanges(Vec<WorktreeChanged>),

    /// [`Detached`](Self::Detached), with what ended the attachment.
    ///
    /// Sent instead of `Detached` to a peer that negotiated
    /// [`Features::DETACH_REASON`], and never alongside it: a client receives
    /// exactly one end-of-attachment message, and which of the two it is
    /// depends only on the bit. See [`PROTO_MINOR`] for why this is an
    /// appended variant rather than a field.
    ///
    /// It carries a reason only for the detaches the *daemon* decided. A user
    /// who pressed the detach key is told nothing new — they know — and that
    /// path still answers with a plain `Detached`.
    DetachedBecause {
        reason: DetachReason,
    },

    /// The answer to [`ClientMsg::ListAgentNotes`]: one entry per agent the
    /// daemon knows of, in no promised order.
    AgentNotes(Vec<AgentNote>),

    /// The answer to [`ClientMsg::ListAgentTokens`], one entry per agent that
    /// has reported any, and to [`ClientMsg::ReportAgentTokens`], the one run
    /// it was recorded against.
    AgentTokens(Vec<RunTokens>),
}

/// What an agent last said about its state, and since when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNote {
    pub run: artm_core::RunId,
    /// When the agent entered the state it is in, in milliseconds since the
    /// Unix epoch by the daemon's clock: the same clock as [`crate::Event`]'s
    /// `ts_ms`, so a client can mix the two.
    pub state_since_ms: u64,
    /// The harness's note on that state, for display and never for parsing.
    /// `None` when the report that set it gave none.
    pub note: Option<String>,
}

/// Why the daemon ended an attachment.
///
/// Both variants are the daemon's decision rather than the client's, which is
/// the line this type draws: a client that asked to detach needs no
/// explanation, and a client whose session disappeared underneath it needs one
/// badly. Without this, a terminal that empties and exits is indistinguishable
/// from a crash — which was the second half of the freeze this type was added
/// to cure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetachReason {
    /// The session's last pane exited, so the session ended with it.
    ///
    /// The pane and its status are the ones from the final
    /// [`DaemonMsg::PaneExit`], repeated here on purpose: the two messages
    /// arrive in one batch and a client that has already torn its screen down
    /// should not have to correlate them to print one sentence.
    LastPaneExited { pane: PaneId, code: Option<i32>, signal: Option<i32> },
    /// The session was killed — [`ClientMsg::KillSession`], from this client or
    /// another one.
    SessionKilled,
}

/// What one worktree has in it, as of the daemon's last sample.
///
/// Two numbers rather than a bool, because the sidebar draws a magnitude and
/// because the two halves answer differently-shaped questions: `uncommitted` is
/// work in progress and `commits` is work an agent finished. A caller that only
/// wants "anything?" takes `uncommitted > 0 || commits > 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeChanged {
    pub worktree: WorktreeId,
    /// Modified, staged, untracked and conflicted paths together. A path that
    /// is both staged and modified again counts twice; see
    /// [`artm_worktree::Changes`](../../artm-worktree/SPEC.md).
    pub uncommitted: u32,
    /// Commits this worktree has and the ref it was branched from does not.
    pub commits: u32,
}

/// One worktree, as a listing describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSummary {
    pub id: WorktreeId,
    /// Where it is on disk.
    pub path: String,
    /// The repository it was made from, which is the session's own directory.
    pub repo: String,
    /// `None` for a detached HEAD.
    pub branch: Option<String>,
    /// Whether artm created it. An adopted one is never removed without
    /// `include_adopted`, and the primary worktree is never removed at all.
    pub created_by_artm: bool,
    /// Sessions whose panes are working in it. A worktree in use is not a
    /// removal candidate, and this is the number that says so.
    pub in_use_by: u32,
}

/// What one removal did, or why it did nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalResult {
    pub worktree: WorktreeId,
    /// Empty when the worktree was removed.
    pub refusals: Vec<String>,
}

/// One session's working directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPath {
    pub session: SessionId,
    /// Absolute, as the daemon resolved it when the session was created.
    ///
    /// A `String` rather than a `PathBuf` because this is a wire type: a path
    /// is bytes on Unix and a lossless `PathBuf` on the wire would be a
    /// portability decision this protocol has no reason to take. The daemon
    /// resolved it from its own filesystem, so the client renders it and never
    /// opens it.
    pub cwd: String,
}

impl ClientMsg {
    /// The feature bit this message requires, if any.
    ///
    /// Checked before sending, so an unnegotiated message is a clear local error
    /// rather than a decode failure at the peer.
    ///
    /// **This match is exhaustive and has no wildcard arm, deliberately.** A
    /// `_ => None` arm would silently class every future message as ungated,
    /// which is the one mistake the whole negotiation mechanism exists to
    /// prevent — and the failure would be a mis-decode at an old peer, not an
    /// error anybody could read. Adding a variant must break the build here.
    #[must_use]
    pub const fn required_feature(&self) -> Option<Features> {
        match self {
            Self::Subscribe(_) | Self::Unsubscribe => Some(Features::EVENTS),
            Self::CheckProvider { .. } => Some(Features::PROVIDER_CHECK),
            Self::ListSessionPaths => Some(Features::SESSION_PATHS),
            Self::ReportAgentState { .. } | Self::ListAgents => Some(Features::AGENT_STATE),
            Self::SpawnHarness { .. } => Some(Features::HARNESS_SPAWN),
            Self::SpawnHarnessTask { .. } => Some(Features::SPAWN_TASK),
            Self::SpawnWith { .. } => Some(Features::SPAWN_OPTIONS),
            Self::ListWorktrees | Self::RemoveWorktree { .. } => Some(Features::WORKTREE_ADMIN),
            Self::ListWorktreeChanges => Some(Features::WORKTREE_CHANGES),
            Self::ListAgentNotes => Some(Features::AGENT_NOTES),
            Self::ReportAgentTokens { .. } | Self::ListAgentTokens => Some(Features::AGENT_TOKENS),
            Self::CheckedAgentReport { .. } => Some(Features::REPORT_RULES),
            Self::Scroll { .. } | Self::RequestSnapshot { .. } => Some(Features::SCROLLBACK),
            // A run control is ungated — interrupting a run must work against
            // a peer that offers nothing — but one of its actions is newer than
            // the message, and an old peer mis-decodes an unknown tag in a
            // field exactly as it would an unknown message. So the bit follows
            // the *value*, the way `Attach`'s does below.
            Self::RunControl { action, .. } => match action {
                RunAction::Restart => Some(Features::RUN_RESTART),
                RunAction::Interrupt | RunAction::Kill | RunAction::SetLabel { .. } => None,
            },
            // The third of the same shape, and the one where the field is an
            // enum of *operations*: the window ops are newer than the message
            // that carries them, so the bit is required only when the `op` is
            // one of them. The pane ops this message has always carried must
            // keep working against a peer that offers nothing.
            Self::SetLayout { op, .. } => op.required_feature(),
            // Passthrough is a field rather than its own message, so the bit is
            // required only when the field is set. Attaching without it must
            // work against a peer that offers nothing.
            Self::Attach { passthrough, .. } => {
                if *passthrough {
                    Some(Features::PASSTHROUGH)
                } else {
                    None
                }
            }
            Self::Hello { .. }
            | Self::Ping { .. }
            | Self::ListSessions
            | Self::CreateSession { .. }
            | Self::Detach
            | Self::KillSession { .. }
            | Self::KillServer
            | Self::Input { .. }
            | Self::Resize { .. }
            | Self::SpawnRun { .. }
            | Self::Wait { .. } => None,
        }
    }
}

impl DaemonMsg {
    /// The feature bit this message requires, if any.
    ///
    /// Exhaustive and wildcard-free for the same reason as
    /// [`ClientMsg::required_feature`], and it matters more on this side: the
    /// daemon is the one that would be pushing an unnegotiated message at a
    /// client which cannot skip it.
    #[must_use]
    pub const fn required_feature(&self) -> Option<Features> {
        match self {
            Self::Events(_) => Some(Features::EVENTS),
            Self::ProviderStatus(_) => Some(Features::PROVIDER_CHECK),
            Self::Passthrough { .. } => Some(Features::PASSTHROUGH),
            Self::Snapshot { .. } => Some(Features::SCROLLBACK),
            Self::SessionPaths(_) => Some(Features::SESSION_PATHS),
            Self::AgentList(_) => Some(Features::AGENT_STATE),
            Self::WorktreeList { .. } => Some(Features::WORKTREE_ADMIN),
            Self::WorktreeChanges(_) => Some(Features::WORKTREE_CHANGES),
            Self::DetachedBecause { .. } => Some(Features::DETACH_REASON),
            Self::AgentNotes(_) => Some(Features::AGENT_NOTES),
            Self::AgentTokens(_) => Some(Features::AGENT_TOKENS),
            Self::HelloOk { .. }
            | Self::HelloErr { .. }
            | Self::Pong { .. }
            | Self::SessionList(_)
            | Self::Attached { .. }
            | Self::Detached
            | Self::FrameDelta { .. }
            | Self::PaneTitle { .. }
            | Self::PaneBell { .. }
            | Self::PaneExit { .. }
            | Self::WaitResult { .. }
            | Self::Error { .. } => None,
        }
    }

    /// Roughly what this message will cost on the wire.
    ///
    /// An estimate on purpose. A byte budget is spent *before* a message is
    /// encoded — the daemon decides whether a client's outbound lane will hold
    /// it one layer above the codec — and encoding first to find out would be
    /// paying for every encode twice over for the one in a thousand that does
    /// not fit. The same reasoning `GridDelta::weight` gives, applied to the
    /// enclosing message, and the numbers come from the same place: the
    /// variable-length parts counted, the fixed parts rounded up to a word or
    /// two.
    ///
    /// It is therefore not a wire fact and nothing on the wire may be derived
    /// from it. A reader bounds a frame by its header's `len` and by
    /// [`crate::MAX_PAYLOAD`], which are exact.
    #[must_use]
    pub fn approx_len(&self) -> usize {
        /// Enough for a variant tag, a pane id and a length prefix.
        const FIXED: usize = 32;
        FIXED
            + match self {
                Self::FrameDelta { panes, .. } => {
                    panes.iter().map(|(_, d)| 16 + d.weight()).sum::<usize>()
                }
                Self::Snapshot { grid, .. } => grid.weight(),
                Self::Passthrough { bytes, .. } => bytes.len(),
                Self::Events(events) => events.len() * 64,
                Self::SessionList(s) => s.len() * 128,
                Self::SessionPaths(p) => p.len() * 128,
                Self::AgentList(a) => a.len() * 128,
                Self::WorktreeList { worktrees, .. } => worktrees.len() * 192,
                Self::WorktreeChanges(c) => c.len() * 64,
                Self::AgentNotes(n) => {
                    n.iter().map(|a| 32 + a.note.as_ref().map_or(0, String::len)).sum()
                }
                Self::AgentTokens(t) => t.len() * 48,
                Self::Attached { session, .. } => 128 + session.panes.len() * 128,
                Self::Error { text, .. } => text.len(),
                Self::PaneTitle { title, .. } => title.len(),
                Self::HelloOk { daemon_version, .. } => daemon_version.len(),
                Self::ProviderStatus(_)
                | Self::HelloErr { .. }
                | Self::Pong { .. }
                | Self::Detached
                | Self::DetachedBecause { .. }
                | Self::PaneBell { .. }
                | Self::PaneExit { .. }
                | Self::WaitResult { .. } => 0,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key;

    #[test]
    fn negotiated_features_are_the_intersection() {
        let agreed = Features::client_default() & Features::daemon_default();
        assert!(agreed.contains(Features::EVENTS));
        assert!(
            !agreed.contains(Features::JSON_CODEC),
            "the client does not advertise the json codec, so it must not be agreed"
        );
        assert!(
            !agreed.contains(Features::KITTY_KBD),
            "a daemon-only feature must not end up in the intersection"
        );
    }

    /// Each gated message must declare its bit, or an older peer would mis-decode
    /// it instead of rejecting it.
    #[test]
    fn gated_messages_declare_their_feature() {
        assert_eq!(
            ClientMsg::Subscribe(Subscription::default()).required_feature(),
            Some(Features::EVENTS)
        );
        assert_eq!(
            ClientMsg::Scroll { pane: PaneId::from_parts(1, 1), to: ScrollTarget::Bottom }
                .required_feature(),
            Some(Features::SCROLLBACK)
        );
        assert_eq!(
            ClientMsg::Attach {
                session: None,
                caps: ClientCaps::minimal(Size::new(80, 24)),
                passthrough: true
            }
            .required_feature(),
            Some(Features::PASSTHROUGH)
        );
        assert_eq!(ClientMsg::ListSessions.required_feature(), None);
        assert_eq!(
            DaemonMsg::Passthrough { pane: PaneId::from_parts(1, 1), bytes: vec![] }
                .required_feature(),
            Some(Features::PASSTHROUGH)
        );
    }

    /// A layout message carries its bit according to the op in it, so a client
    /// talking to a daemon with no tabs is refused locally for the four window
    /// ops and served for the eight it has always had. Without this, a split
    /// would start needing a bit nobody advertises.
    #[test]
    fn only_the_window_half_of_a_layout_message_needs_the_tabs_bit() {
        let window = WindowId::from_parts(1, 1);
        let tabbed = ClientMsg::SetLayout { window, op: LayoutOp::CycleWindow { delta: 1 } };
        assert_eq!(tabbed.required_feature(), Some(Features::TABS));
        assert_eq!(
            ClientMsg::SetLayout { window, op: LayoutOp::NewWindow }.required_feature(),
            Some(Features::TABS)
        );
        let paned = ClientMsg::SetLayout { window, op: LayoutOp::Equalize };
        assert_eq!(paned.required_feature(), None, "the ops that predate the bit must stay free");
        assert!(LayoutOp::CloseWindow.is_window_op());
        assert!(!LayoutOp::Close { pane: PaneId::from_parts(1, 1) }.is_window_op());
    }

    #[test]
    fn attach_without_passthrough_needs_no_feature() {
        let m = ClientMsg::Attach {
            session: None,
            caps: ClientCaps::minimal(Size::new(80, 24)),
            passthrough: false,
        };
        assert_eq!(m.required_feature(), None);
    }

    /// The claim that scrollback needed no new message, held to the wire.
    ///
    /// `Snapshot`'s region has carried a signed `top` since the first commit,
    /// so a window of history is an existing message with an existing shape and
    /// an existing feature bit. If this regresses — a codec that clamps, a
    /// region that goes unsigned — the next person reaches for a new variant,
    /// and under postcard every variant after it renumbers.
    #[test]
    fn a_snapshot_of_scrollback_is_an_ordinary_snapshot_on_the_wire() {
        let size = Size::new(8, 4);
        let mut grid = artm_grid::Grid::new(size, artm_grid::Limits::default());
        for i in 0..20 {
            grid.feed(format!("l{i}\r\n").as_bytes());
        }
        let region = Region { top: -4, bot: 0, left: 0, right: 8 };
        let msg = DaemonMsg::Snapshot {
            pane: PaneId::from_parts(1, 1),
            grid: Box::new(grid.snapshot_window(region, 4)),
        };
        assert_eq!(msg.required_feature(), Some(Features::SCROLLBACK), "the bit already exists");
        let bytes = postcard::to_allocvec(&msg).unwrap();
        let back: DaemonMsg = postcard::from_bytes(&bytes).unwrap();
        let DaemonMsg::Snapshot { grid: back, .. } = back else { panic!("not a snapshot") };
        assert_eq!(back.region, region, "a negative region must survive the round trip");
        assert_eq!(back.rows.len(), 4);
    }

    #[test]
    fn protocol_constants_are_what_the_socket_path_uses() {
        assert_eq!(PROTO_MAJOR, 0);
        assert_eq!(MAGIC, *b"ARTM");
    }
}
