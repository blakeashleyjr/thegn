//! A small, stable hasher.
//!
//! FNV-1a over 64 bits. It is used where the hash must be **the same on
//! every platform and Rust version** (element ids that accesskit will expose,
//! golden dumps) and where the key is hashed on every warm frame (the text
//! caches), so it avoids SipHash's setup cost. It is not collision-hard:
//! every cache that keys on it compares the stored key on a hit.

use std::hash::{Hash, Hasher};

const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a, 64 bit.
#[derive(Clone, Copy, Debug)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(OFFSET)
    }
}

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(PRIME);
        }
    }
}

/// The FNV-1a hash of one value.
pub fn hash_of<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = Fnv::default();
    v.hash(&mut h);
    h.finish()
}

/// Accumulates the inputs of one memoised zone build.
///
/// Floats hash by bit pattern. Every `push_*` mixes a separator so that
/// `("ab", "c")` and `("a", "bc")` differ.
#[derive(Clone, Debug, Default)]
pub struct InputHasher(Fnv);

impl InputHasher {
    /// A fresh accumulator.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mix any hashable value.
    pub fn put<T: Hash + ?Sized>(&mut self, v: &T) -> &mut Self {
        v.hash(&mut self.0);
        self.0.write_u8(0xff);
        self
    }

    /// Mix a float by its bits.
    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.put(&v.to_bits())
    }

    /// Mix a rectangle.
    pub fn rect(&mut self, r: thegn_gfx::Rect) -> &mut Self {
        self.f32(r.x).f32(r.y).f32(r.w).f32(r.h)
    }

    /// Mix an optional rectangle.
    pub fn opt_rect(&mut self, r: Option<thegn_gfx::Rect>) -> &mut Self {
        match r {
            Some(r) => self.put(&true).rect(r),
            None => self.put(&false),
        }
    }

    /// The accumulated hash.
    pub fn finish(&self) -> u64 {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_published_fnv1a_vectors() {
        let mut h = Fnv::default();
        h.write(b"");
        assert_eq!(h.finish(), 0xcbf2_9ce4_8422_2325);
        let mut h = Fnv::default();
        h.write(b"a");
        assert_eq!(h.finish(), 0xaf63_dc4c_8601_ec8c);
        let mut h = Fnv::default();
        h.write(b"foobar");
        assert_eq!(h.finish(), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn input_hasher_separates_fields() {
        let a = InputHasher::new().put("ab").put("c").finish();
        let b = InputHasher::new().put("a").put("bc").finish();
        assert_ne!(a, b);
        assert_eq!(
            InputHasher::new().f32(1.5).finish(),
            InputHasher::new().f32(1.5).finish()
        );
    }
}
