//! `epoll_data` packing.
//!
//! `epoll` hands back a single 64-bit word per event. artm packs three things into
//! it — what kind of fd fired, which slot it belongs to, and that slot's generation
//! — so the daemon never has to maintain a side table keyed by raw fd, and never
//! confuses an event for a dead pane with the live pane that recycled its slot.
//!
//! Layout, high to low: `kind: u8 | generation: u16 | slot: u32`, with 8 bits spare.

use crate::slotmap::Key;

/// What sort of file descriptor an epoll event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TokenKind {
    /// The listening unix socket. Readable means a client is connecting.
    Listener = 1,
    /// A connected client's socket.
    Client = 2,
    /// A pane's PTY controller fd.
    Pty = 3,
    /// A pane's pidfd. Readable means the child exited; reap with `waitid`.
    Exit = 4,
    /// The single `timerfd` driving the frame tick and all deadlines.
    Timer = 5,
    /// The single `eventfd` used by worker threads and the signal handler.
    Wake = 6,
}

impl TokenKind {
    const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Listener),
            2 => Some(Self::Client),
            3 => Some(Self::Pty),
            4 => Some(Self::Exit),
            5 => Some(Self::Timer),
            6 => Some(Self::Wake),
            _ => None,
        }
    }
}

/// A packed `(kind, slot, generation)` triple, as stored in `epoll_data`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EpollToken(u64);

const KIND_SHIFT: u32 = 56;
const GEN_SHIFT: u32 = 32;
const SLOT_MASK: u64 = 0xffff_ffff;
const GEN_MASK: u64 = 0xffff;

impl EpollToken {
    #[must_use]
    pub const fn new(kind: TokenKind, slot: u32, generation: u16) -> Self {
        Self(((kind as u64) << KIND_SHIFT) | ((generation as u64) << GEN_SHIFT) | slot as u64)
    }

    /// Pack a token for a singleton fd that has no slot (timer, wake, listener).
    #[must_use]
    pub const fn singleton(kind: TokenKind) -> Self {
        Self::new(kind, 0, 0)
    }

    /// Pack a token from a slot-map key.
    #[must_use]
    pub fn for_key<K: Key>(kind: TokenKind, key: K) -> Self {
        Self::new(kind, key.slot(), key.generation())
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The kind, or `None` if the word does not decode to a known kind.
    ///
    /// A `None` here means a bug or a corrupted word; the daemon logs and drops
    /// the event rather than guessing.
    #[must_use]
    pub const fn kind(self) -> Option<TokenKind> {
        #[allow(clippy::cast_possible_truncation)]
        let k = (self.0 >> KIND_SHIFT) as u8;
        TokenKind::from_u8(k)
    }

    #[must_use]
    pub const fn slot(self) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        let s = (self.0 & SLOT_MASK) as u32;
        s
    }

    #[must_use]
    pub const fn generation(self) -> u16 {
        #[allow(clippy::cast_possible_truncation)]
        let g = ((self.0 >> GEN_SHIFT) & GEN_MASK) as u16;
        g
    }

    /// Recover the typed key this token refers to.
    #[must_use]
    pub fn key<K: Key>(self) -> K {
        K::from_parts(self.slot(), self.generation())
    }

    /// Decode fully, rejecting unknown kinds.
    #[must_use]
    pub fn decode(self) -> Option<(TokenKind, u32, u16)> {
        Some((self.kind()?, self.slot(), self.generation()))
    }
}

impl std::fmt::Debug for EpollToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind() {
            Some(k) => {
                write!(f, "EpollToken({k:?}, slot={}, gen={})", self.slot(), self.generation())
            }
            None => write!(f, "EpollToken(invalid, raw={:#x})", self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PaneId;

    #[test]
    fn roundtrips_every_kind_at_boundary_values() {
        let kinds = [
            TokenKind::Listener,
            TokenKind::Client,
            TokenKind::Pty,
            TokenKind::Exit,
            TokenKind::Timer,
            TokenKind::Wake,
        ];
        for kind in kinds {
            for slot in [0u32, 1, 4096, u32::MAX] {
                for generation in [0u16, 1, u16::MAX] {
                    let t = EpollToken::new(kind, slot, generation);
                    let raw = t.raw();
                    let back = EpollToken::from_raw(raw);
                    assert_eq!(
                        back.decode(),
                        Some((kind, slot, generation)),
                        "{kind:?} {slot} {generation}"
                    );
                }
            }
        }
    }

    #[test]
    fn fields_do_not_bleed_into_each_other() {
        // Max slot and max generation together must not corrupt the kind.
        let t = EpollToken::new(TokenKind::Pty, u32::MAX, u16::MAX);
        assert_eq!(t.kind(), Some(TokenKind::Pty));
        assert_eq!(t.slot(), u32::MAX);
        assert_eq!(t.generation(), u16::MAX);
    }

    #[test]
    fn key_roundtrip_preserves_generation() {
        let id = PaneId::from_parts(17, 9);
        let t = EpollToken::for_key(TokenKind::Pty, id);
        assert_eq!(t.key::<PaneId>(), id);
    }

    #[test]
    fn unknown_kind_decodes_to_none_rather_than_panicking() {
        let bogus = EpollToken::from_raw(0xff00_0000_0000_0000);
        assert_eq!(bogus.kind(), None);
        assert_eq!(bogus.decode(), None);
        assert!(format!("{bogus:?}").contains("invalid"));
    }

    #[test]
    fn zero_word_is_not_a_valid_token() {
        assert_eq!(EpollToken::from_raw(0).kind(), None);
    }
}
