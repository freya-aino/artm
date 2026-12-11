//! What the daemon knows about one connected client.
//!
//! The negotiated feature set lives here rather than in the connection,
//! because the rule it exists to enforce — *a client without `SCROLLBACK` must
//! not be sent scrollback* — is enforced where messages are addressed, not
//! where bytes are written. See [`crate::Daemon::handle`].

use artm_core::{ClientId, SessionId, SlotMap};
use artm_proto::{ClientCaps, Negotiated, Subscription};

/// One connected client.
#[derive(Debug, Clone)]
pub struct ClientState {
    /// What the handshake agreed to. Every message addressed to this client is
    /// checked against it.
    pub negotiated: Negotiated,
    pub version: String,
    /// The session this client is attached to, if any. A client may be
    /// connected without being attached: `artm ls` never attaches.
    pub attached: Option<SessionId>,
    /// The terminal this client is driving, from its `Attach`.
    pub caps: Option<ClientCaps>,
    /// Whether this client asked for raw pty bytes as well as deltas.
    pub passthrough: bool,
    /// The event subscription, if the client has one.
    pub subscription: Option<Subscription>,
    /// Events held back for this client's `coalesce_ms` window, and when the
    /// window opened.
    pub pending_events: Vec<artm_proto::Event>,
    pub coalesce_since_ms: u64,
    /// The last event sequence number this client has been sent.
    pub last_seq: u64,
    /// Bytes queued for this client that the socket has not taken. Grown by
    /// the writer, read here so the daemon can decide to resync instead of
    /// queueing another delta.
    pub queued_bytes: usize,
    /// Panes owed a snapshot because a delta was dropped for this client.
    pub owes_snapshot: Vec<artm_core::PaneId>,
}

impl ClientState {
    #[must_use]
    pub fn new(negotiated: Negotiated, version: String, now_ms: u64) -> Self {
        Self {
            negotiated,
            version,
            attached: None,
            caps: None,
            passthrough: false,
            subscription: None,
            pending_events: Vec::new(),
            coalesce_since_ms: now_ms,
            last_seq: 0,
            queued_bytes: 0,
            owes_snapshot: Vec::new(),
        }
    }

    /// Whether a message may be sent to this client at all.
    #[must_use]
    pub fn allows(&self, msg: &artm_proto::DaemonMsg) -> bool {
        self.negotiated.allows(msg.required_feature())
    }

    /// Whether this client's coalesce window has elapsed.
    ///
    /// A subscriber with `coalesce_ms = 0` is answered on the tick it asked on,
    /// which is what a `Wait` needs; a dashboard asks for 100ms and is woken ten
    /// times a second instead of sixty.
    #[must_use]
    pub fn coalesce_elapsed(&self, now_ms: u64) -> bool {
        let window = self.subscription.as_ref().map_or(0, |s| u64::from(s.coalesce_ms));
        now_ms.saturating_sub(self.coalesce_since_ms) >= window
    }
}

/// Every connected client, keyed by the id the handshake minted.
///
/// A [`SlotMap`] for the same reason panes are: a client id must not be reused,
/// so a reply computed for a client that has since hung up cannot be delivered
/// to the one that took its slot.
#[derive(Debug, Default)]
pub struct ClientTable {
    inner: SlotMap<ClientId, ClientState>,
}

impl ClientTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, state: ClientState) -> ClientId {
        self.inner.insert(state)
    }

    #[must_use]
    pub fn get(&self, id: ClientId) -> Option<&ClientState> {
        self.inner.get(id)
    }

    pub fn get_mut(&mut self, id: ClientId) -> Option<&mut ClientState> {
        self.inner.get_mut(id)
    }

    pub fn remove(&mut self, id: ClientId) -> Option<ClientState> {
        self.inner.remove(id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ClientId, &ClientState)> + '_ {
        self.inner.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (ClientId, &mut ClientState)> + '_ {
        self.inner.iter_mut()
    }

    /// The clients attached to one session.
    pub fn attached_to(&self, session: SessionId) -> impl Iterator<Item = ClientId> + '_ {
        self.inner
            .iter()
            .filter(move |(_, c)| c.attached == Some(session))
            .map(|(id, _)| id)
    }

    /// How many clients are attached to one session.
    #[must_use]
    pub fn attach_count(&self, session: SessionId) -> u32 {
        u32::try_from(self.attached_to(session).count()).unwrap_or(u32::MAX)
    }

    /// Every client with an event subscription.
    pub fn subscribers(&self) -> impl Iterator<Item = ClientId> + '_ {
        self.inner.iter().filter(|(_, c)| c.subscription.is_some()).map(|(id, _)| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_core::Key as _;
    use artm_proto::{Codec, DaemonMsg, Features};

    fn negotiated(features: Features) -> Negotiated {
        Negotiated { features, codec: Codec::Postcard, proto_minor: artm_proto::PROTO_MINOR }
    }

    fn state(features: Features) -> ClientState {
        ClientState::new(negotiated(features), "test".into(), 0)
    }

    #[test]
    fn a_client_without_the_scrollback_bit_is_not_allowed_a_snapshot() {
        let without = state(Features::empty());
        let snapshot = DaemonMsg::Snapshot {
            pane: artm_core::PaneId::from_parts(0, 1),
            grid: Box::new(
                artm_grid::Grid::with_size(artm_core::Size::new(4, 2))
                    .snapshot(artm_core::Region::viewport(artm_core::Size::new(4, 2))),
            ),
        };
        assert!(!without.allows(&snapshot));
        assert!(state(Features::SCROLLBACK).allows(&snapshot));
        // An ungated message goes to everyone.
        assert!(without.allows(&DaemonMsg::Detached));
    }

    #[test]
    fn a_hung_up_clients_slot_is_reused_but_its_id_is_not() {
        let mut t = ClientTable::new();
        let first = t.insert(state(Features::empty()));
        t.remove(first);
        let second = t.insert(state(Features::empty()));
        assert_eq!(first.slot(), second.slot(), "the slot is reused");
        assert_ne!(first, second, "the id is not");
        assert!(t.get(first).is_none(), "a reply for the dead client finds nothing");
    }

    #[test]
    fn attachment_counting_sees_only_the_session_asked_about() {
        let mut t = ClientTable::new();
        let a = t.insert(state(Features::empty()));
        let b = t.insert(state(Features::empty()));
        let c = t.insert(state(Features::empty()));
        let one = SessionId::from_parts(0, 1);
        let two = SessionId::from_parts(1, 1);
        t.get_mut(a).unwrap().attached = Some(one);
        t.get_mut(b).unwrap().attached = Some(one);
        t.get_mut(c).unwrap().attached = Some(two);
        assert_eq!(t.attach_count(one), 2);
        assert_eq!(t.attach_count(two), 1);
        let mut attached: Vec<_> = t.attached_to(one).collect();
        attached.sort_by_key(|id| id.slot());
        assert_eq!(attached, vec![a, b]);
    }

    #[test]
    fn a_subscriber_with_no_coalesce_window_is_answered_on_the_same_tick() {
        let mut s = state(Features::EVENTS);
        s.subscription = Some(Subscription { coalesce_ms: 0, ..Subscription::default() });
        assert!(s.coalesce_elapsed(0));
        s.subscription = Some(Subscription { coalesce_ms: 100, ..Subscription::default() });
        s.coalesce_since_ms = 50;
        assert!(!s.coalesce_elapsed(100));
        assert!(s.coalesce_elapsed(150));
    }

}
