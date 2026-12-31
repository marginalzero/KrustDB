//! High-speed non-cryptographic hashing and open-addressing flat tables
//! for internal analytical kernels (grouping, joins, distinct, symbol interning).
use std::hash::{BuildHasher, Hasher};

const K64: u64 = 0x517c_c1b7_2722_0a95;
const MIX_A: u64 = 0xbf58_476d_1ce4_e5b9;
const MIX_B: u64 = 0x94d0_49bb_1331_11eb;

/// Fast 64-bit avalanche mix (splitmix64 finalizer).
#[inline(always)]
pub(crate) fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(MIX_A);
    x ^= x >> 27;
    x = x.wrapping_mul(MIX_B);
    x ^ (x >> 31)
}

/// Fast 32-bit hash for symbol IDs and narrow integers.
#[inline(always)]
pub(crate) fn mix32(x: u32) -> usize {
    (u64::from(x).wrapping_mul(K64) >> 32) as usize
}

/// Fast 128-bit hash for packed two-column keys.
#[inline(always)]
pub(crate) fn mix128(x: u128) -> u64 {
    let lo = x as u64;
    let hi = (x >> 64) as u64;
    mix64(lo ^ hi.wrapping_mul(K64))
}

/// Fast 192-bit hash for packed multi-column keys (up to 6 x 32-bit or 3 x 64-bit).
#[inline(always)]
pub(crate) fn mix192(x: [u64; 3]) -> u64 {
    mix64(x[0] ^ x[1].wrapping_mul(K64) ^ x[2].wrapping_mul(MIX_A))
}

/// Fast 256-bit hash for packed multi-column keys (up to 8 x 32-bit or 4 x 64-bit).
#[inline(always)]
pub(crate) fn mix256(x: [u64; 4]) -> u64 {
    mix64((x[0] ^ x[1].wrapping_mul(K64)) ^ (x[2].wrapping_mul(MIX_A) ^ x[3].wrapping_mul(MIX_B)))
}

/// Non-cryptographic fast hasher for internal query-scoped maps and sets.
#[derive(Default, Clone)]
pub(crate) struct FastHasher {
    state: u64,
}

impl FastHasher {
    #[inline(always)]
    fn add_word(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(K64);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let word = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.add_word(word);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_ne_bytes(bytes[..4].try_into().unwrap());
            self.add_word(u64::from(word));
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let word = u16::from_ne_bytes(bytes[..2].try_into().unwrap());
            self.add_word(u64::from(word));
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_word(u64::from(b));
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.add_word(u64::from(i));
    }

    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.add_word(u64::from(i));
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.add_word(u64::from(i));
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn write_i32(&mut self, i: i32) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn write_i64(&mut self, i: i64) {
        self.add_word(i as u64);
    }

    #[inline(always)]
    fn finish(&self) -> u64 {
        self.state ^ (self.state >> 32)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FastBuildHasher;

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher::default()
    }
}

pub(crate) type FastHashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;
pub(crate) type FastHashSet<K> = std::collections::HashSet<K, FastBuildHasher>;

/// Key trait for open-addressing flat group tables. Every bit pattern of `K`
/// is valid because empty slots are tracked by `group == EMPTY_GROUP`.
pub(crate) trait FlatKey: Copy + Eq + Default {
    fn flat_hash64(self) -> u64;

    #[inline(always)]
    fn flat_hash(self) -> usize {
        self.flat_hash64() as usize
    }
}

impl FlatKey for u32 {
    #[inline(always)]
    fn flat_hash64(self) -> u64 {
        mix64(u64::from(self))
    }

    #[inline(always)]
    fn flat_hash(self) -> usize {
        mix32(self)
    }
}

impl FlatKey for u64 {
    #[inline(always)]
    fn flat_hash64(self) -> u64 {
        mix64(self)
    }
}

impl FlatKey for u128 {
    #[inline(always)]
    fn flat_hash64(self) -> u64 {
        mix128(self)
    }
}

impl FlatKey for [u64; 3] {
    #[inline(always)]
    fn flat_hash64(self) -> u64 {
        mix192(self)
    }
}

impl FlatKey for [u64; 4] {
    #[inline(always)]
    fn flat_hash64(self) -> u64 {
        mix256(self)
    }
}

const EMPTY_GROUP: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Slot<K> {
    key: K,
    group: u32,
}

/// Cache-friendly open-addressing table mapping exact primitive/packed keys
/// to dense `u32` group indices, with inline key verification and zero
/// pointer chasing back into input columns.
pub(crate) struct FlatGroupTable<K: FlatKey> {
    slots: Vec<Slot<K>>,
    mask: usize,
    len: usize,
    grow_at: usize,
}

impl<K: FlatKey> FlatGroupTable<K> {
    pub(crate) fn with_capacity(expected_groups: usize) -> Self {
        let cap = (expected_groups.saturating_mul(2)).max(64).next_power_of_two();
        Self {
            slots: vec![Slot { key: K::default(), group: EMPTY_GROUP }; cap],
            mask: cap - 1,
            len: 0,
            grow_at: (cap * 5) / 8,
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_cap = self.slots.len() * 2;
        let new_mask = new_cap - 1;
        let mut new_slots = vec![Slot { key: K::default(), group: EMPTY_GROUP }; new_cap];
        for slot in &self.slots {
            if slot.group != EMPTY_GROUP {
                let mut idx = slot.key.flat_hash() & new_mask;
                while new_slots[idx].group != EMPTY_GROUP {
                    idx = (idx + 1) & new_mask;
                }
                new_slots[idx] = *slot;
            }
        }
        self.slots = new_slots;
        self.mask = new_mask;
        self.grow_at = (new_cap * 5) / 8;
    }

    /// Return `(group_id, is_new)`. When `key` is unseen, assigns `self.len as u32`.
    #[inline(always)]
    pub(crate) fn insert_or_get(&mut self, key: K) -> (usize, bool) {
        self.insert_or_get_hashed(key, key.flat_hash())
    }

    /// Variant of `insert_or_get` using a precomputed `flat_hash()` value.
    #[inline(always)]
    pub(crate) fn insert_or_get_hashed(&mut self, key: K, hash: usize) -> (usize, bool) {
        if self.len >= self.grow_at {
            self.grow();
        }
        let mask = self.mask;
        let mut idx = hash & mask;
        loop {
            let slot = &mut self.slots[idx];
            if slot.group == EMPTY_GROUP {
                let g = self.len as u32;
                slot.key = key;
                slot.group = g;
                self.len += 1;
                return (g as usize, true);
            }
            if slot.key == key {
                return (slot.group as usize, false);
            }
            idx = (idx + 1) & mask;
        }
    }

    #[cfg(test)]
    #[inline(always)]
    fn get(&self, key: K) -> Option<u32> {
        let mask = self.mask;
        let mut idx = key.flat_hash() & mask;
        loop {
            let slot = self.slots[idx];
            if slot.group == EMPTY_GROUP {
                return None;
            }
            if slot.key == key {
                return Some(slot.group);
            }
            idx = (idx + 1) & mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_group_table_handles_sentinels_and_resizing() {
        let mut t = FlatGroupTable::<u64>::with_capacity(8);
        let keys = [0u64, u64::MAX, i64::MIN as u64, 1, 42, 0, u64::MAX];
        let mut expected = Vec::new();
        for &k in &keys {
            let pos = expected.iter().position(|&x| x == k);
            let (g, is_new) = t.insert_or_get(k);
            match pos {
                Some(p) => {
                    assert!(!is_new);
                    assert_eq!(g, p);
                }
                None => {
                    assert!(is_new);
                    assert_eq!(g, expected.len());
                    expected.push(k);
                }
            }
        }
        for i in 0..2000u64 {
            let (g, _) = t.insert_or_get(i.wrapping_mul(17));
            assert_eq!(t.get(i.wrapping_mul(17)), Some(g as u32));
        }
        assert_eq!(t.get(999_999_999), None);
    }

    #[test]
    fn flat_group_table_handles_wide_packed_keys() {
        let mut t3 = FlatGroupTable::<[u64; 3]>::with_capacity(8);
        assert_eq!(t3.insert_or_get([1, 2, 3]), (0, true));
        assert_eq!(t3.insert_or_get([1, 2, 4]), (1, true));
        assert_eq!(t3.insert_or_get([1, 2, 3]), (0, false));
        assert_eq!(t3.get([1, 2, 4]), Some(1));

        let mut t4 = FlatGroupTable::<[u64; 4]>::with_capacity(8);
        assert_eq!(t4.insert_or_get([u64::MAX, 0, 7, 9]), (0, true));
        assert_eq!(t4.insert_or_get([u64::MAX, 0, 7, 9]), (0, false));
        assert_eq!(t4.get([u64::MAX, 0, 7, 9]), Some(0));
    }
}
