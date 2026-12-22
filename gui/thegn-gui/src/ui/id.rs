//! Stable element identity.
//!
//! An [`ElementId`] names one interactive or addressable element by **where
//! it lives** (its zone) and **what it is** (a key: a row key, a button
//! name). It is a hash, so it is `Copy`, cheap to compare and the same on
//! every frame and every platform; hover, press, focus, animation state and
//! (later) accesskit node ids all hang off it. Two elements in one zone with
//! the same key are the same element by definition — keys must be unique per
//! zone, which `HitMap` debug-asserts at registration.

use std::hash::Hash;

use super::hash::{Fnv, hash_of};

/// A stable, hashable element identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ElementId(u64);

impl ElementId {
    /// The id of `key` within `zone`.
    pub fn new<K: Hash + ?Sized>(zone: u32, key: &K) -> Self {
        Self(hash_of(&(zone, key)))
    }

    /// A child of this element (a sub-part such as a row's "+" button).
    pub fn child<K: Hash + ?Sized>(self, key: &K) -> Self {
        let mut h = Fnv::default();
        std::hash::Hasher::write_u64(&mut h, self.0);
        key.hash(&mut h);
        Self(std::hash::Hasher::finish(&h))
    }

    /// The raw value, e.g. an accesskit `NodeId`.
    pub fn raw(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_deterministic_and_distinguish_zone_key_and_parent() {
        assert_eq!(ElementId::new(1, "a"), ElementId::new(1, "a"));
        assert_ne!(ElementId::new(1, "a"), ElementId::new(2, "a"));
        assert_ne!(ElementId::new(1, "a"), ElementId::new(1, "b"));
        let row = ElementId::new(3, &7usize);
        assert_ne!(row.child("plus"), row);
        assert_ne!(row.child("plus"), row.child("close"));
        assert_eq!(row.child("plus"), ElementId::new(3, &7usize).child("plus"));
    }

    #[test]
    fn ids_are_pinned_across_builds() {
        // Accesskit node ids and goldens depend on this never moving: FNV-1a
        // over the little-endian zone, the key bytes and the str terminator.
        assert_eq!(ElementId::new(0, "x").raw(), 0xd683_5dfa_2870_d8b8);
        assert_eq!(ElementId::new(3, &7usize).raw(), 0xaec5_514d_4132_2aa1);
    }
}
