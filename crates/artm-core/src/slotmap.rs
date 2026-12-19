//! A generational slot map.
//!
//! This exists rather than a dependency because artm hands its keys out — over
//! the wire to clients, and into `state.json` — and must detect a stale one
//! addressing a recycled slot. That is the nastiest bug class the daemon has: a
//! pane dies, its slot is reused by a new pane, and a request naming the dead
//! pane writes into the live one. The generation counter makes that detectable,
//! and `get` returns `None` instead of the wrong value.
//!
//! The rationale used to be narrower — the hand-written `epoll` loop stored keys
//! *inside* `epoll_data`, so a queued event for a dead fd was the hazard. That
//! loop is gone (ADR-0033) and the hazard is not: it moved from the kernel's
//! event queue to every id artm has ever published.

use std::marker::PhantomData;

/// A key that packs a slot index and a generation.
///
/// Implementors are produced by [`crate::ids`]; see that module for the layout.
pub trait Key: Copy + Eq + std::fmt::Debug {
    fn from_parts(slot: u32, generation: u16) -> Self;
    fn slot(self) -> u32;
    fn generation(self) -> u16;
}

#[derive(Debug)]
struct Slot<V> {
    /// Even generation means vacant, odd means occupied. Incremented on both
    /// insert and remove, so a key minted before a removal can never match again.
    generation: u16,
    value: Option<V>,
}

/// A map from generational keys to values, with O(1) insert, lookup and removal
/// and stable slot indices.
#[derive(Debug)]
pub struct SlotMap<K, V> {
    slots: Vec<Slot<V>>,
    free: Vec<u32>,
    len: usize,
    _k: PhantomData<fn() -> K>,
}

impl<K: Key, V> Default for SlotMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Key, V> SlotMap<K, V> {
    #[must_use]
    pub const fn new() -> Self {
        Self { slots: Vec::new(), free: Vec::new(), len: 0, _k: PhantomData }
    }

    #[must_use]
    pub fn with_capacity(n: usize) -> Self {
        Self { slots: Vec::with_capacity(n), free: Vec::new(), len: 0, _k: PhantomData }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of slots ever allocated, live or not. Useful for sizing bitsets that
    /// are indexed by slot (the daemon's dirty-pane set does exactly this).
    #[must_use]
    pub fn slot_capacity(&self) -> usize {
        self.slots.len()
    }

    /// Insert a value, returning its key.
    ///
    /// # Panics
    /// If more than `u32::MAX` slots would be allocated, or a slot's generation
    /// would exceed `u16::MAX`. Both are unreachable in practice: the former needs
    /// four billion live panes, the latter 65535 insert/remove cycles on one slot,
    /// and the generation saturates rather than wrapping (see `remove`).
    pub fn insert(&mut self, value: V) -> K {
        self.len += 1;
        if let Some(slot) = self.free.pop() {
            let s = &mut self.slots[slot as usize];
            debug_assert!(s.value.is_none(), "free list yielded an occupied slot");
            s.generation = s.generation.wrapping_add(1);
            s.value = Some(value);
            return K::from_parts(slot, s.generation);
        }
        let slot = u32::try_from(self.slots.len()).expect("slot index overflow");
        // First generation is 1 (odd = occupied).
        self.slots.push(Slot { generation: 1, value: Some(value) });
        K::from_parts(slot, 1)
    }

    /// Insert a value that needs to know its own key.
    ///
    /// Panes and sessions store their own id, so they cannot be constructed
    /// before the slot map has allocated one. This reserves the slot, hands the
    /// key to `f`, and stores what comes back.
    pub fn insert_with<F: FnOnce(K) -> V>(&mut self, f: F) -> K {
        self.len += 1;
        let (slot, generation) = match self.free.pop() {
            Some(slot) => {
                let s = &mut self.slots[slot as usize];
                debug_assert!(s.value.is_none(), "free list yielded an occupied slot");
                s.generation = s.generation.wrapping_add(1);
                (slot, s.generation)
            }
            None => {
                let slot = u32::try_from(self.slots.len()).expect("slot index overflow");
                self.slots.push(Slot { generation: 1, value: None });
                (slot, 1)
            }
        };
        let key = K::from_parts(slot, generation);
        self.slots[slot as usize].value = Some(f(key));
        key
    }

    /// Returns the value iff the key's generation still matches.
    #[must_use]
    pub fn get(&self, key: K) -> Option<&V> {
        let s = self.slots.get(key.slot() as usize)?;
        if s.generation == key.generation() { s.value.as_ref() } else { None }
    }

    #[must_use]
    pub fn get_mut(&mut self, key: K) -> Option<&mut V> {
        let s = self.slots.get_mut(key.slot() as usize)?;
        if s.generation == key.generation() { s.value.as_mut() } else { None }
    }

    #[must_use]
    pub fn contains(&self, key: K) -> bool {
        self.get(key).is_some()
    }

    /// Remove and return the value, iff the key is still live.
    pub fn remove(&mut self, key: K) -> Option<V> {
        let s = self.slots.get_mut(key.slot() as usize)?;
        if s.generation != key.generation() {
            return None;
        }
        let v = s.value.take()?;
        // Saturate rather than wrap. Wrapping could make an ancient key valid
        // again, which is precisely the bug this type exists to prevent; a
        // saturated slot is simply retired and never reused.
        if s.generation == u16::MAX {
            tracing::warn!(slot = key.slot(), "slot generation exhausted; retiring slot");
        } else {
            s.generation += 1;
            self.free.push(key.slot());
        }
        self.len -= 1;
        Some(v)
    }

    pub fn iter(&self) -> impl Iterator<Item = (K, &V)> + '_ {
        self.slots.iter().enumerate().filter_map(|(i, s)| {
            let v = s.value.as_ref()?;
            let slot = u32::try_from(i).ok()?;
            Some((K::from_parts(slot, s.generation), v))
        })
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (K, &mut V)> + '_ {
        self.slots.iter_mut().enumerate().filter_map(|(i, s)| {
            let generation = s.generation;
            let v = s.value.as_mut()?;
            let slot = u32::try_from(i).ok()?;
            Some((K::from_parts(slot, generation), v))
        })
    }

    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.slots.iter().filter_map(|s| s.value.as_ref())
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> + '_ {
        self.slots.iter_mut().filter_map(|s| s.value.as_mut())
    }

    /// Remove every entry for which `keep` returns false.
    pub fn retain(&mut self, mut keep: impl FnMut(K, &mut V) -> bool) {
        let doomed: Vec<K> =
            self.iter_mut().filter_map(|(k, v)| if keep(k, v) { None } else { Some(k) }).collect();
        for k in doomed {
            self.remove(k);
        }
    }

    pub fn clear(&mut self) {
        let all: Vec<K> = self.keys().collect();
        for k in all {
            self.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TestKey(u32, u16);
    impl Key for TestKey {
        fn from_parts(slot: u32, generation: u16) -> Self {
            Self(slot, generation)
        }
        fn slot(self) -> u32 {
            self.0
        }
        fn generation(self) -> u16 {
            self.1
        }
    }

    type Map = SlotMap<TestKey, &'static str>;

    #[test]
    fn insert_get_remove_roundtrip() {
        let mut m = Map::new();
        let a = m.insert("a");
        let b = m.insert("b");
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(a), Some(&"a"));
        assert_eq!(m.get(b), Some(&"b"));
        assert_eq!(m.remove(a), Some("a"));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get(a), None);
        assert_eq!(m.remove(a), None, "double remove must not resurrect");
    }

    /// This is the test the whole type exists for.
    #[test]
    fn stale_key_does_not_alias_a_recycled_slot() {
        let mut m = Map::new();
        let old = m.insert("old");
        assert_eq!(m.remove(old), Some("old"));
        let new = m.insert("new");
        assert_eq!(new.slot(), old.slot(), "slot should be reused");
        assert_ne!(new.generation(), old.generation(), "generation must differ");
        assert_eq!(m.get(old), None, "stale key must not see the new value");
        assert_eq!(m.get(new), Some(&"new"));
        assert_eq!(m.remove(old), None, "stale key must not remove the new value");
        assert_eq!(m.get(new), Some(&"new"));
    }

    #[test]
    fn generation_parity_marks_occupancy() {
        let mut m = Map::new();
        let k = m.insert("x");
        assert_eq!(k.generation() % 2, 1, "occupied slots have odd generations");
        m.remove(k);
        let k2 = m.insert("y");
        assert_eq!(k2.generation() % 2, 1);
    }

    #[test]
    fn retain_and_iteration_see_only_live_entries() {
        let mut m = Map::new();
        let keys: Vec<_> = ["a", "b", "c", "d"].into_iter().map(|v| m.insert(v)).collect();
        m.remove(keys[1]);
        let mut seen: Vec<_> = m.values().copied().collect();
        seen.sort_unstable();
        assert_eq!(seen, vec!["a", "c", "d"]);

        m.retain(|_, v| *v != "c");
        let mut seen: Vec<_> = m.values().copied().collect();
        seen.sort_unstable();
        assert_eq!(seen, vec!["a", "d"]);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn many_cycles_reuse_slots_without_growing() {
        let mut m = Map::new();
        for _ in 0..1000 {
            let k = m.insert("v");
            m.remove(k);
        }
        assert!(m.is_empty());
        assert_eq!(m.slot_capacity(), 1, "one slot should be recycled throughout");
    }

    #[test]
    fn insert_with_hands_the_key_to_the_constructor() {
        let mut m: SlotMap<TestKey, TestKey> = SlotMap::new();
        // The stored value is its own key, which is what panes need.
        let k = m.insert_with(|key| key);
        assert_eq!(m.get(k), Some(&k));
        assert_eq!(m.len(), 1);

        m.remove(k);
        let k2 = m.insert_with(|key| key);
        assert_eq!(k2.slot(), k.slot(), "slots are still recycled");
        assert_ne!(k2, k, "but the generation differs");
        assert_eq!(m.get(k), None);
        assert_eq!(m.get(k2), Some(&k2));
    }

    #[test]
    fn clear_empties_the_map() {
        let mut m = Map::new();
        for v in ["a", "b", "c"] {
            m.insert(v);
        }
        m.clear();
        assert!(m.is_empty());
        assert_eq!(m.values().count(), 0);
    }
}
