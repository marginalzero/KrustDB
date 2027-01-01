//! Budgeted metadata for repeated scans of large immutable columns.
//! Quantities and reductions never live in the symbol index.
use super::Items;
use std::sync::{Mutex, OnceLock, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}};

const MIN_ROWS: usize = 262_144;
static LIVE: AtomicUsize = AtomicUsize::new(0);

fn budget() -> usize {
    static BUDGET: OnceLock<usize> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("KRUSTDB_SCAN_BYTES").ok().and_then(|s| s.parse().ok()).unwrap_or(64 << 20)
    })
}

#[derive(Default)]
pub(super) struct Narrow {
    seen: AtomicBool,
    scan: OnceLock<Scan>,
}

// Each column has a single element type. Symbol order and integer
// encodings share the same reservation and invalidation rules.
enum Scan {
    Symbols(Packed<crate::Sym>),
    Bytes(Packed<u8>),
    Biased(Packed<u8>),
    Wider(OnceLock<Option<Box<Packed<u16>>>>, AtomicUsize),
}

struct Packed<T> {
    data: Vec<T>,
    reserved: usize,
}

impl<T> Packed<T> {
    fn allocate(len: usize) -> Option<Self> {
        let reserved = len.checked_mul(size_of::<T>())?;
        let limit = budget();
        #[allow(deprecated, reason = "fetch_update also supports the Rust 1.91 Docker build")]
        LIVE.fetch_update(Relaxed, Relaxed, |used| {
            used.checked_add(reserved).filter(|&n| n <= limit)
        }).ok()?;
        let mut packed = Self { data: Vec::new(), reserved };
        packed.data.try_reserve_exact(len).ok()?;
        Some(packed)
    }
}

impl Items<crate::Sym> {
    /// Store actual symbols, not slots relative to a potentially changing
    /// global symbol span. Only full-column grouping may populate this.
    pub(crate) fn remember_symbol_order(&self, order: &[crate::Sym]) {
        if self.len() < MIN_ROWS || self.is_mapped() || crate::memory::index_budget() != 0
            || order.len() > self.len() / 4 || budget() == 0
        {
            return;
        }
        let cell = &self.index.get_or_init(Default::default).narrow.scan;
        if cell.get().is_none() && let Some(mut keys) = Packed::allocate(order.len()) {
            keys.data.extend_from_slice(order);
            let _ = cell.set(Scan::Symbols(keys));
        }
    }

    pub(crate) fn symbol_order(&self) -> Option<&[crate::Sym]> {
        if crate::memory::index_budget() != 0 { return None; }
        match self.index.get()?.narrow.scan.get()? {
            Scan::Symbols(keys) => Some(&keys.data),
            _ => None,
        }
    }
}

impl<T> Drop for Packed<T> {
    fn drop(&mut self) {
        LIVE.fetch_sub(self.reserved, Relaxed);
    }
}

trait NarrowInt: Copy + Default + Send {
    const MAX: u64;
    fn cast(v: i64) -> Self;
}

impl NarrowInt for u8 {
    const MAX: u64 = u8::MAX as u64;
    fn cast(v: i64) -> Self { v as u8 }
}

impl NarrowInt for u16 {
    const MAX: u64 = u16::MAX as u64;
    fn cast(v: i64) -> Self { v as u16 }
}

// Zero denotes q null. Codes 1..=255 are ordered from -127 through 127.
// The explicit range check keeps -128 distinct from the null sentinel.
#[derive(Clone, Copy)]
pub(crate) struct ByteScan<'a> {
    pub data: &'a [u8],
    pub biased: bool,
}

impl ByteScan<'_> {
    pub fn code(self, v: i64) -> Option<u8> {
        if !self.biased {
            u8::try_from(v).ok()
        } else {
            biased_code(v)
        }
    }

    pub fn key(self, code: u8) -> i64 {
        match (self.biased, code) {
            (false, v) => i64::from(v),
            (true, 0) => i64::MIN,
            (true, v) => i64::from(v) - 128,
        }
    }
}

fn biased_code(v: i64) -> Option<u8> {
    if v == i64::MIN {
        Some(0)
    } else if (-127..=127).contains(&v) {
        Some((v + 128) as u8)
    } else {
        None
    }
}

impl<T: NarrowInt> Packed<T> {
    fn encode(xs: &[i64], threads: usize) -> Option<Self> {
        Self::encode_as::<false>(xs, threads)
    }

    fn encode_as<const BIASED: bool>(xs: &[i64], threads: usize) -> Option<Self> {
        // A sample can reject an unsuitable column, never authorize truncation.
        if xs.iter().step_by((xs.len() / 64).max(1)).any(|&x| {
            if BIASED { biased_code(x).is_none() } else { x as u64 > T::MAX }
        }) {
            return None;
        }
        let mut packed = Self::allocate(xs.len())?;
        packed.data.resize(xs.len(), T::default());
        let workers = threads.min(xs.len() / MIN_ROWS).max(1);
        if workers == 1 {
            Self::pack_into::<BIASED>(xs, &mut packed.data)?;
        } else {
            let step = xs.len().div_ceil(workers).next_multiple_of(128);
            let parts: Vec<_> = packed.data.chunks_mut(step).map(Mutex::new).collect();
            let checks = crate::pool::collect_parallel(parts.len(), |tid| {
                let mut dst = parts[tid].lock().unwrap_or_else(|e| e.into_inner());
                let start = tid * step;
                Self::pack_into::<BIASED>(&xs[start..start + dst.len()], &mut dst)
            });
            for result in checks { result?; }
        }
        Some(packed)
    }

    fn pack_into<const BIASED: bool>(xs: &[i64], output: &mut [T]) -> Option<()> {
        if BIASED {
            for (&v, dst) in xs.iter().zip(output) {
                *dst = T::cast(i64::from(biased_code(v)?));
            }
            return Some(());
        }
        let (chunks, rest) = xs.as_chunks::<32>();
        let (blocks, tail) = output.as_chunks_mut::<32>();
        for (chunk, dst) in chunks.iter().zip(blocks) {
            if chunk.iter().fold(0i64, |bits, &v| bits | v) as u64 > T::MAX {
                return None;
            }
            *dst = chunk.map(T::cast);
        }
        for (&v, dst) in rest.iter().zip(tail) {
            if v as u64 > T::MAX {
                return None;
            }
            *dst = T::cast(v);
        }
        Some(())
    }
}

impl Items<i64> {
    /// The first scan stays on the original column. The second can create a
    /// packed representation shared by immutable clones. Mutation detaches it
    /// through the same index lifetime as a first-position lookup.
    pub(crate) fn narrow_scan(&self, threads: usize) -> Option<&[u8]> {
        self.byte_scan(threads).filter(|s| !s.biased).map(|s| s.data)
    }

    /// Consult an existing unsigned scan without counting a first use or
    /// initiating packing. A signed or nullable encoding needs decoding.
    pub(crate) fn existing_unsigned_scan(&self) -> Option<&[u8]> {
        if crate::memory::index_budget() != 0 { return None; }
        match self.index.get()?.narrow.scan.get()? {
            Scan::Bytes(bytes) => Some(&bytes.data),
            _ => None,
        }
    }

    pub(crate) fn byte_scan(&self, threads: usize) -> Option<ByteScan<'_>> {
        self.scan(threads, false)
    }

    /// Optionally prepare a sealed batch of long values before publishing it.
    /// Returns true if a byte scan is available. This hint observes the same
    /// process budget and mutation rules as lazy scans. It never packs words.
    pub fn prepare_byte_scan(&self) -> bool {
        self.scan(crate::pool::query_threads(0), true).is_some()
    }

    fn scan(&self, threads: usize, eager: bool) -> Option<ByteScan<'_>> {
        if self.len() < MIN_ROWS || self.is_mapped() || crate::memory::index_budget() != 0
            || self.len() > budget()
        {
            return None;
        }
        let state = &self.index.get_or_init(Default::default).narrow;
        if !eager && state.scan.get().is_none() && !state.seen.swap(true, Relaxed) {
            return None;
        }
        let scan = state.scan.get_or_init(|| match Packed::encode(self, threads) {
            Some(bytes) => Scan::Bytes(bytes),
            None => match Packed::encode_as::<true>(self, threads) {
                Some(bytes) => Scan::Biased(bytes),
                None => Scan::Wider(OnceLock::new(), AtomicUsize::new(0)),
            },
        });
        match scan {
            Scan::Bytes(bytes) => Some(ByteScan { data: &bytes.data, biased: false }),
            Scan::Biased(bytes) => Some(ByteScan { data: &bytes.data, biased: true }),
            Scan::Wider(..) | Scan::Symbols(_) => None,
        }
    }

    /// A repeated full-column scan can use a second width under the
    /// same process-wide budget. Never pack a slice or mapped storage.
    pub(crate) fn narrow_words(&self, threads: usize) -> Option<&[u16]> {
        if self.len() > budget() / 2 || self.is_mapped() || crate::memory::index_budget() != 0 {
            return None;
        }
        let Scan::Wider(words, _) = self.index.get()?.narrow.scan.get()? else {
            return None;
        };
        words.get_or_init(|| Packed::encode(self, threads).map(Box::new))
            .as_ref().map(|packed| packed.data.as_slice())
    }

    /// A plain sum can read the wide column cheaply. Defer the extra
    /// packing pass on short-lived snapshots, while reusing a word
    /// representation immediately if a different operation built one.
    pub(crate) fn sum_words(&self, threads: usize) -> Option<&[u16]> {
        let Scan::Wider(words, sums) = self.index.get()?.narrow.scan.get()? else { return None; };
        // The first byte probe does not create a scan. Three more
        // uncompressed sums allow a read-heavy column to distinguish
        // itself from a feed that changes between a few readers.
        if words.get().is_none() && sums.fetch_add(1, Relaxed) < 3 {
            return None;
        }
        self.narrow_words(threads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_checks_all_lanes_and_the_tail() {
        for i in [0, 1, 30, 31, 32, 8192, 8194] {
            for v in [i64::MIN, -1, 256, 1 << 40, i64::MAX] {
                let mut source = vec![255; 8195];
                source[i] = v;
                assert!(Packed::<u8>::encode(&source, 1).is_none());
            }
        }
    }

    #[test]
    fn parallel_packing_checks_every_worker_and_final_tail() {
        let n = 4 * MIN_ROWS + 3;
        if budget() < n { return; }
        let mut xs = vec![211; n];
        let packed = Packed::<u8>::encode(&xs, 4).unwrap();
        assert_eq!(packed.data, vec![211; n]);
        drop(packed);
        for i in [125, MIN_ROWS + 211, 2 * MIN_ROWS + 491, 3 * MIN_ROWS + 700, n - 1] {
            xs[i] = 256;
            assert!(Packed::<u8>::encode(&xs, 4).is_none());
            xs[i] = 211;
        }
    }

    #[test]
    fn repeated_scans_and_position_indexes_coexist_and_detach_together() {
        if budget() < MIN_ROWS || crate::memory::index_budget() != 0 {
            return;
        }
        let mut source: Items<i64> = (0..MIN_ROWS).map(|n| (n & 255) as i64).collect();
        let original = source.clone();
        let positions = source.cached(|| 17usize);
        assert!(source.existing_unsigned_scan().is_none());
        assert!(source.narrow_scan(4).is_none());
        let bytes = original.narrow_scan(4).unwrap();
        assert_eq!(source.existing_unsigned_scan(), Some(bytes));
        assert!(bytes.iter().zip(original.iter()).all(|(&b, &x)| i64::from(b) == x));
        assert!(std::sync::Arc::ptr_eq(&positions, &original.cached(|| 1usize)));
        source.make_mut()[13] = i64::MIN;
        assert!(source.narrow_scan(4).is_none());
        assert!(source.narrow_scan(4).is_none());
        assert_eq!(original.narrow_scan(4).unwrap()[13], 13);
        assert_eq!(*source.cached(|| 3usize), 3);
    }

    #[test]
    fn narrow_words_share_one_reservation_and_release_on_last_drop() {
        // Use a process of our own to check the process-wide budget.
        const CHILD: &str = "KRUSTDB_TEST_WORD_BUDGET";
        let n = MIN_ROWS + 15;
        if std::env::var_os(CHILD).is_none() {
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "items::narrow::tests::narrow_words_share_one_reservation_and_release_on_last_drop"])
                .env(CHILD, "1")
                .env("KRUSTDB_SCAN_BYTES", (2 * n).to_string())
                .output().unwrap();
            assert!(run.status.success(), "{run:?}");
            assert!(String::from_utf8_lossy(&run.stdout).contains("1 passed"));
            return;
        }
        assert_eq!(LIVE.load(Relaxed), 0);
        for invalid in [-1, i64::MIN, i64::MAX, 65_536] {
            let mut v = vec![512; n];
            v[n - 2] = invalid;
            assert!(Packed::<u16>::encode(&v, 4).is_none());
            assert_eq!(LIVE.load(Relaxed), 0);
        }

        let mut changing: Items<i64> = vec![10_000; n].into();
        for _ in 0..4 {
            assert!(changing.byte_scan(4).is_none());
            assert!(changing.sum_words(4).is_none());
            assert_eq!(LIVE.load(Relaxed), 0);
        }
        assert_eq!(changing.sum_words(4).unwrap()[0], 10_000);
        assert_eq!(LIVE.load(Relaxed), 2 * n);
        changing.make_mut()[0] = -1;
        assert_eq!(LIVE.load(Relaxed), 0);
        assert!(changing.sum_words(4).is_none());

        let mut prices: Items<i64> = vec![65_535; n].into();
        assert!(prices.narrow_scan(4).is_none());
        assert!(prices.narrow_words(4).is_none());
        assert!(prices.narrow_scan(4).is_none());
        let alias = prices.clone();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let words = alias.narrow_words(4).unwrap();
                    assert_eq!(words[n - 1], 65_535);
                    assert_eq!(words.as_ptr(), prices.narrow_words(4).unwrap().as_ptr());
                });
            }
        });
        assert_eq!(LIVE.load(Relaxed), 2 * n);
        assert_eq!(prices.sum_words(4).unwrap().as_ptr(), alias.narrow_words(4).unwrap().as_ptr());
        assert!(Packed::<u8>::encode(&vec![1; n], 1).is_none());
        let sym = crate::Sym::new("alpha");
        let mut keys: Items<crate::Sym> = vec![sym; n].into();
        let other = keys.clone();
        let positions = keys.cached(|| 10usize);
        keys.remember_symbol_order(&[sym]);
        assert!(keys.symbol_order().is_none()); // full word reservation
        prices.make_mut()[42] = 65_536;
        assert!(prices.narrow_words(4).is_none());
        assert_eq!(alias.narrow_words(4).unwrap()[42], 65_535);
        drop(alias);
        assert_eq!(LIVE.load(Relaxed), 0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| keys.remember_symbol_order(&[sym]));
            }
        });
        assert_eq!(LIVE.load(Relaxed), size_of::<crate::Sym>());
        assert!(std::sync::Arc::ptr_eq(&positions, &keys.cached(|| 0usize)));
        assert_eq!(other.symbol_order(), Some([sym].as_slice()));
        keys.make_mut()[0] = crate::Sym::new("beta");
        assert!(keys.symbol_order().is_none());
        assert_eq!(other.symbol_order(), Some([sym].as_slice()));
        drop(other);
        assert_eq!(LIVE.load(Relaxed), 0);
    }

    #[test]
    fn sealed_batches_validate_biased_codes_and_detach() {
        for x in -127..=127 {
            let scan = ByteScan { data: &[], biased: true };
            assert_eq!(scan.key(scan.code(x).unwrap()), x);
        }
        assert_eq!(biased_code(i64::MIN), Some(0));
        for v in [-128, 128, i64::MAX, i64::MIN + 1] {
            assert_eq!(biased_code(v), None);
        }
        let n = MIN_ROWS + 3;
        if budget() < n || crate::memory::index_budget() != 0 { return; }
        let mut xs: Items<i64> = (0..n).map(|i| [i64::MIN, -127, 0, 127][i % 4]).collect();
        assert!(xs.prepare_byte_scan());
        let alias = xs.clone();
        assert!(alias.existing_unsigned_scan().is_none());
        assert!(alias.narrow_scan(1).is_none());
        let scan = alias.byte_scan(4).unwrap();
        assert!(scan.biased);
        assert!(scan.data.iter().zip(xs.iter()).all(|(&code, &x)| scan.key(code) == x));
        xs.make_mut()[n - 1] = -128;
        assert!(!xs.prepare_byte_scan());
        assert!(xs.byte_scan(4).is_none());
        assert!(alias.prepare_byte_scan());
    }
}
