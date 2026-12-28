//! Typed ids.
//!
//! Each id packs a slot index and a generation into a single `u64`, so an id is
//! both a [`crate::slotmap::Key`] and something cheap to put on the wire or in a
//! JSON state file.
//!
//! Layout: `generation << 32 | (slot + 1)`. The `+1` keeps the value non-zero,
//! which lets `Option<Id>` be niche-optimised to 8 bytes.
//!
//! Ids are *not* reused across a remove/insert cycle even though slots are,
//! because the generation differs. That matters for persistence: a `RunId` written
//! into `state.json` will never silently refer to a different run later.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::slotmap::Key;

macro_rules! define_id {
    ($(#[$m:meta])* $name:ident, $prefix:literal) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(NonZeroU64);

        /// Through [`Self::from_raw`], so an id read off the wire or out of a
        /// file is held to the same rule as one rebuilt by hand: a packed id
        /// whose slot half is zero is not one `from_parts` can produce, and
        /// `slot()` on it would compute `0 - 1`.
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = u64::deserialize(d)?;
                Self::from_raw(raw).ok_or_else(|| {
                    serde::de::Error::custom(format!("{raw} is not a valid {} id", Self::PREFIX))
                })
            }
        }

        impl $name {
            /// The prefix used when displaying this id, e.g. `"pane"`.
            pub const PREFIX: &'static str = $prefix;

            #[must_use]
            pub const fn raw(self) -> u64 {
                self.0.get()
            }

            /// Rebuild an id from its raw packed form.
            ///
            /// Returns `None` for zero, which is never a valid id, and for an id
            /// whose slot half is zero, which no `from_parts` produces.
            #[must_use]
            pub const fn from_raw(raw: u64) -> Option<Self> {
                // The low 32 bits hold `slot + 1` and are never zero in an id
                // `from_parts` made; one that is zero would underflow `slot()`.
                if raw & 0xffff_ffff == 0 {
                    return None;
                }
                match NonZeroU64::new(raw) {
                    Some(n) => Some(Self(n)),
                    None => None,
                }
            }
        }

        impl Key for $name {
            fn from_parts(slot: u32, generation: u16) -> Self {
                // The packing stores `slot + 1` in the low 32 bits so that a zero
                // slot still yields a non-zero id. That leaves exactly one slot
                // number the layout cannot represent: `u32::MAX + 1` carries into
                // bit 32, which is the generation field, and the id silently
                // becomes a different (slot, generation) pair. `slot()` would then
                // compute `0u32 - 1` and panic in debug or wrap in release.
                //
                // Reaching it needs four billion live slots, so this is a bound on
                // the encoding rather than a bug anyone will hit. It is asserted
                // anyway: an invariant that holds only by arithmetic coincidence
                // should say so, and the alternative is a corrupted id that reads
                // as a valid one. The existing round-trip test deliberately uses
                // `u32::MAX - 1` for precisely this reason.
                debug_assert!(
                    slot != u32::MAX,
                    "slot u32::MAX cannot be packed: slot + 1 carries into the generation field",
                );
                let packed = (u64::from(generation) << 32) | (u64::from(slot) + 1);
                // SAFETY-free construction: slot + 1 >= 1, so packed is never zero.
                Self(NonZeroU64::new(packed).expect("slot + 1 is always non-zero"))
            }

            fn slot(self) -> u32 {
                // Truncation is the intent: the low 32 bits hold slot + 1.
                #[allow(clippy::cast_possible_truncation)]
                let low = (self.0.get() & 0xffff_ffff) as u32;
                low - 1
            }

            fn generation(self) -> u16 {
                // Truncation is the intent, as in `slot` above: `from_parts` shifted a
                // `u16` left by 32, so bits 32..48 are the whole generation and bits
                // 48..64 are always zero. Discarding them is exact, not lossy.
                #[allow(clippy::cast_possible_truncation)]
                let g = (self.0.get() >> 32) as u16;
                g
            }
        }

        /// Shown as `prefix:slot` — short enough to type at a prompt, which is why
        /// these are not UUIDs. The generation is deliberately hidden: only one
        /// generation of a slot is ever live, so it would be noise.
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}:{}", $prefix, self.slot())
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}:{}@{}", $prefix, self.slot(), self.generation())
            }
        }
    };
}

define_id!(
    /// A workspace: a project root, usually a git repository.
    WorkspaceId,
    "ws"
);
define_id!(
    /// A git worktree belonging to a workspace.
    WorktreeId,
    "wt"
);
define_id!(
    /// A detachable session. Survives client exit.
    SessionId,
    "sess"
);
define_id!(
    /// A tab within a session.
    WindowId,
    "win"
);
define_id!(
    /// A single terminal pane, owning one PTY.
    PaneId,
    "pane"
);
define_id!(
    /// One agent invocation in a pane.
    RunId,
    "run"
);
define_id!(
    /// A connected client.
    ClientId,
    "client"
);
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_roundtrip() {
        for (slot, generation) in [(0, 1), (1, 1), (7, 3), (u32::MAX - 1, u16::MAX), (12345, 9)] {
            let id = PaneId::from_parts(slot, generation);
            assert_eq!(id.slot(), slot, "slot roundtrip");
            assert_eq!(id.generation(), generation, "generation roundtrip");
        }
    }

    #[test]
    fn slot_zero_is_representable_and_nonzero_internally() {
        let id = PaneId::from_parts(0, 1);
        assert_eq!(id.slot(), 0);
        assert_ne!(id.raw(), 0);
        assert_eq!(std::mem::size_of::<Option<PaneId>>(), 8, "niche optimisation holds");
    }

    #[test]
    fn display_is_short_and_typeable_debug_shows_generation() {
        let id = SessionId::from_parts(3, 5);
        assert_eq!(id.to_string(), "sess:3");
        assert_eq!(format!("{id:?}"), "sess:3@5");
    }

    #[test]
    fn ids_of_the_same_slot_differ_by_generation() {
        let a = RunId::from_parts(4, 1);
        let b = RunId::from_parts(4, 2);
        assert_ne!(a, b, "a recycled slot must not produce an equal id");
    }

    #[test]
    fn raw_roundtrip_rejects_zero() {
        let id = WorktreeId::from_parts(9, 2);
        assert_eq!(WorktreeId::from_raw(id.raw()), Some(id));
        assert_eq!(WorktreeId::from_raw(0), None);
    }

    /// `1 << 32` is non-zero and has a zero slot half: a generation with no
    /// slot, which `from_parts` never makes and `slot()` cannot read.
    #[test]
    fn a_raw_id_with_no_slot_is_refused_by_hand_and_by_serde() {
        assert_eq!(PaneId::from_raw(1 << 32), None);
        assert!(serde_json::from_str::<PaneId>(&(1_u64 << 32).to_string()).is_err());
        let id = PaneId::from_parts(3, 2);
        let back: PaneId = serde_json::from_str(&id.raw().to_string()).expect("a real id reads");
        assert_eq!(back, id);
    }

    #[test]
    fn serde_is_transparent() {
        let id = PaneId::from_parts(6, 1);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, id.raw().to_string(), "serialises as a bare integer");
    }
}
