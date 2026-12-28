//! Requests the attach loop has sent and not yet seen answered.
//!
//! The loop asks the daemon for things in reaction to what it hears: a pane
//! diverged, so ask for a snapshot; a window went stale, so ask for it again;
//! an agent turned up without a session, so ask for the inventory. Every one of
//! those questions used to be asked again on **every** message until the
//! answer arrived — which is exactly when messages arrive fastest, because the
//! usual reason for a resync is that the daemon is dropping deltas under
//! backpressure. This is the bookkeeping that asks once.
//!
//! **What clears an entry.** The answer, when it can be recognised: a viewport
//! snapshot for a resync, any snapshot for a scroll refresh, the listing
//! itself for a listing. The protocol carries no request ids, so a refusal
//! cannot be tied to the request it refuses; instead, everything keyed by pane
//! is forgotten whenever an `Attached` is adopted (every pane is stale again
//! then and the daemon follows with fresh snapshots), and listings are
//! forgotten with it, so a lost reply costs at most one re-ask after the next
//! rebuild rather than wedging the question forever.
//!
//! **Following a new session.** `CreateSession` is answered with an `Attached`
//! for the session it made, or an `Error`, and with no id on either. The daemon
//! handles one connection's requests in order and answers each before reading
//! the next, so the client sends a `Ping` **immediately before** the
//! `CreateSession` as a fence: everything that arrives before the matching
//! `Pong` answers something older, and the first `Attached` for another
//! session — or the first `Error` — after it answers the `CreateSession`. An
//! unsolicited `Attached` for the session already shown (a rebuild) is neither,
//! and leaves the follow armed.

use std::collections::BTreeSet;

use artm_core::{PaneId, SessionId};

/// The listings the loop asks for to fill in what an event cannot carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Listing {
    Sessions,
    Paths,
    Agents,
    Worktrees,
    /// What each agent last said, and since when.
    Notes,
    /// What each agent has spent.
    Tokens,
}

/// Where a `CreateSession` this client means to follow has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Follow {
    #[default]
    Idle,
    /// Sent behind a `Ping` with this token, whose `Pong` has not arrived.
    Fenced(u64),
    /// The fence has passed: the next reply is the `CreateSession`'s.
    Awaiting,
}

/// What an `Attached` for some session means to the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedIs {
    /// The session shown, the first one, or one this client asked to attach
    /// to: adopt it.
    Adopt,
    /// The answer to a followed `CreateSession`: attach to it, and adopt the
    /// reply to *that*.
    Follow,
    /// Another session nobody asked for. Adopting it would point the sidebar
    /// and the mirror at a session the daemon is not streaming.
    Ignore,
}

#[derive(Debug, Default)]
pub struct Pending {
    resyncs: BTreeSet<PaneId>,
    refreshes: BTreeSet<PaneId>,
    listings: BTreeSet<Listing>,
    follow: Follow,
    attach: Option<SessionId>,
    token: u64,
}

impl Pending {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a resync for `pane`; `false` when one is already out.
    pub fn ask_resync(&mut self, pane: PaneId) -> bool {
        self.resyncs.insert(pane)
    }

    /// Record a scroll refresh for `pane`; `false` when one is already out.
    pub fn ask_refresh(&mut self, pane: PaneId) -> bool {
        self.refreshes.insert(pane)
    }

    /// A snapshot for `pane` arrived. `viewport` is whether it was live state
    /// (which answers a resync) rather than a window of history.
    pub fn snapshot_arrived(&mut self, pane: PaneId, viewport: bool) {
        if viewport {
            self.resyncs.remove(&pane);
        }
        self.refreshes.remove(&pane);
    }

    /// Record a listing request; `false` when one is already out.
    pub fn ask_listing(&mut self, listing: Listing) -> bool {
        self.listings.insert(listing)
    }

    pub fn listing_answered(&mut self, listing: Listing) {
        self.listings.remove(&listing);
    }

    #[must_use]
    pub fn listing_outstanding(&self, listing: Listing) -> bool {
        self.listings.contains(&listing)
    }

    /// An `Attached` was adopted: every pane is stale again and the daemon
    /// follows with snapshots, so nothing keyed by an earlier layout is still
    /// owed. The escape hatch for a reply that was refused or lost.
    pub fn reattached(&mut self) {
        self.resyncs.clear();
        self.refreshes.clear();
        self.listings.clear();
    }

    /// Arm a follow, returning the token for the `Ping` to send ahead of the
    /// `CreateSession`.
    pub fn fence_create(&mut self) -> u64 {
        self.token = self.token.wrapping_add(1);
        self.follow = Follow::Fenced(self.token);
        self.token
    }

    /// A `Pong` arrived.
    pub fn pong(&mut self, token: u64) {
        if self.follow == Follow::Fenced(token) {
            self.follow = Follow::Awaiting;
        }
    }

    /// An `Error` arrived. Only the one that answers a fenced
    /// `CreateSession` disarms the follow.
    pub fn error_arrived(&mut self) {
        if self.follow == Follow::Awaiting {
            self.follow = Follow::Idle;
        }
    }

    #[must_use]
    pub fn following(&self) -> bool {
        self.follow != Follow::Idle
    }

    /// An `Attach` for `session` went out.
    pub fn attaching(&mut self, session: SessionId) {
        self.attach = Some(session);
    }

    /// Decide what an `Attached` for `session` is, given the session shown.
    pub fn attached(&mut self, session: SessionId, shown: Option<SessionId>) -> AttachedIs {
        if self.attach == Some(session) {
            self.attach = None;
            return AttachedIs::Adopt;
        }
        if shown.is_none() || shown == Some(session) {
            return AttachedIs::Adopt;
        }
        if self.follow == Follow::Awaiting {
            self.follow = Follow::Idle;
            return AttachedIs::Follow;
        }
        AttachedIs::Ignore
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;

    fn s(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    fn p(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    #[test]
    fn a_resync_is_asked_once_until_its_snapshot_or_a_reattach() {
        let mut q = Pending::new();
        assert!(q.ask_resync(p(1)));
        assert!(!q.ask_resync(p(1)), "already out");
        q.snapshot_arrived(p(1), false);
        assert!(!q.ask_resync(p(1)), "a window does not answer a resync");
        q.snapshot_arrived(p(1), true);
        assert!(q.ask_resync(p(1)));
        q.reattached();
        assert!(q.ask_resync(p(1)), "a reattach forgets what a lost reply owed");
    }

    #[test]
    fn a_refresh_is_answered_by_any_snapshot() {
        let mut q = Pending::new();
        assert!(q.ask_refresh(p(1)));
        assert!(!q.ask_refresh(p(1)));
        q.snapshot_arrived(p(1), false);
        assert!(q.ask_refresh(p(1)));
    }

    #[test]
    fn a_listing_is_asked_once_until_answered() {
        let mut q = Pending::new();
        assert!(q.ask_listing(Listing::Agents));
        assert!(!q.ask_listing(Listing::Agents));
        assert!(q.ask_listing(Listing::Paths), "listings are independent");
        q.listing_answered(Listing::Agents);
        assert!(q.ask_listing(Listing::Agents));
    }

    #[test]
    fn an_error_before_the_fence_does_not_disarm_the_follow() {
        let mut q = Pending::new();
        let t = q.fence_create();
        q.error_arrived();
        assert!(q.following(), "that error answered something older");
        q.pong(t + 1);
        assert!(q.following());
        q.pong(t);
        q.error_arrived();
        assert!(!q.following(), "this one answered the CreateSession");
    }

    #[test]
    fn only_an_attached_for_another_session_after_the_fence_is_followed() {
        let mut q = Pending::new();
        let t = q.fence_create();
        assert_eq!(q.attached(s(2), Some(s(1))), AttachedIs::Ignore, "before the fence");
        q.pong(t);
        assert_eq!(q.attached(s(1), Some(s(1))), AttachedIs::Adopt, "a rebuild of this one");
        assert!(q.following(), "and the follow is still armed");
        assert_eq!(q.attached(s(2), Some(s(1))), AttachedIs::Follow);
        assert!(!q.following());
        assert_eq!(q.attached(s(3), Some(s(1))), AttachedIs::Ignore);
        q.attaching(s(3));
        assert_eq!(q.attached(s(3), Some(s(1))), AttachedIs::Adopt);
    }
}
