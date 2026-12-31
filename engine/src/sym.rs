//! Interned symbols. Each byte sequence has one process-wide dense 32-bit
//! identity, so symbols occupy 4 bytes per element, compare by integer ID,
//! and allow O(1) direct array indexing in grouping, distinct, and joins.
//! Spellings live for the rest of the process, as q's do.
use crate::fast_hash::FastHasher;
use std::{
    alloc::{Layout, alloc_zeroed, handle_alloc_error},
    borrow::Cow,
    fmt,
    hash::{Hash, Hasher},
    ptr,
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering},
    },
};

/// A compact 4-byte interned symbol handle. ID `0` is always the empty symbol
/// (q's symbol null); non-empty symbols receive dense sequential IDs `1, 2, ...`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Sym(u32);

/// Direct-indexed work should scale with the IDs in the input, even if
/// unrelated tables have interned many names. Slot 0 always denotes null.
#[derive(Clone, Copy)]
pub(crate) struct SymSpan {
    offset: u32,
    pub(crate) slots: usize,
}

impl SymSpan {
    /// Disk grouping merges multiple parts in one coordinate system.
    pub(crate) fn global() -> Self {
        Self { offset: 0, slots: Sym::max_id() }
    }

    pub(crate) fn for_column(xs: &[Sym]) -> Self {
        let (mut lo, mut hi) = (u32::MAX, 0u32);
        for &s in xs {
            let id = s.raw_id();
            lo = lo.min(if id == 0 { u32::MAX } else { id });
            hi = hi.max(id);
        }
        if hi == 0 {
            return Self { offset: 0, slots: 1 };
        }
        Self { offset: lo - 1, slots: (hi - lo) as usize + 2 }
    }

    #[inline]
    pub(crate) fn slot(self, sym: Sym) -> u32 {
        sym.raw_id().saturating_sub(self.offset)
    }

    #[inline]
    pub(crate) fn symbol(self, slot: u32) -> Sym {
        Sym::from_raw(if slot == 0 { 0 } else { self.offset + slot })
    }
}

static EMPTY_BYTES: [u8; 0] = [];

const PAGE_BITS: u32 = 12;
const PAGE_SIZE: usize = 1 << PAGE_BITS; // 4096 slots/page (~48 KiB)
const PAGE_MASK: usize = PAGE_SIZE - 1;
const DIR_LEN: usize = 65_536; // up to 268,435,456 unique symbols

struct Page {
    ptrs: [AtomicPtr<u8>; PAGE_SIZE],
    lens: [AtomicU32; PAGE_SIZE],
}

static PAGES: [AtomicPtr<Page>; DIR_LEN] = [const { AtomicPtr::new(ptr::null_mut()) }; DIR_LEN];
static MAX_ID: AtomicU32 = AtomicU32::new(1);
static EMPTY_ADMITTED: AtomicBool = AtomicBool::new(false);

fn store_spelling(id: u32, leaked: &'static [u8]) {
    let page_idx = (id >> PAGE_BITS) as usize;
    let offset = (id as usize) & PAGE_MASK;
    assert!(page_idx < DIR_LEN, "symbol table exhausted page directory");
    let mut page = PAGES[page_idx].load(Ordering::Acquire);
    if page.is_null() {
        let layout = Layout::new::<Page>();
        // SAFETY: `Page` consists solely of `AtomicPtr` and `AtomicU32` for which
        // all-zero bytes are valid null/zero initial values.
        let raw = unsafe { alloc_zeroed(layout) }.cast::<Page>();
        if raw.is_null() {
            handle_alloc_error(layout);
        }
        page = raw;
        PAGES[page_idx].store(page, Ordering::Release);
    }
    let byte_len = u32::try_from(leaked.len()).expect("symbol spelling exceeds 4 GiB");
    // SAFETY: `offset < PAGE_SIZE` and callers hold the intern lock,
    // so each slot is written at most once before its `Sym(id)` is published.
    unsafe {
        let p = &*page;
        p.lens[offset].store(byte_len, Ordering::Relaxed);
        p.ptrs[offset].store(leaked.as_ptr().cast_mut(), Ordering::Release);
    }
}

#[inline(always)]
fn lookup_bytes(id: u32) -> &'static [u8] {
    if id == 0 {
        return &EMPTY_BYTES;
    }
    let page_idx = (id >> PAGE_BITS) as usize;
    let offset = (id as usize) & PAGE_MASK;
    let page = PAGES[page_idx].load(Ordering::Acquire);
    // SAFETY: Every published `id` installed its page and slot with Release ordering.
    unsafe {
        let p = &*page;
        let ptr = p.ptrs[offset].load(Ordering::Acquire);
        let len = p.lens[offset].load(Ordering::Relaxed) as usize;
        std::slice::from_raw_parts(ptr, len)
    }
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> usize {
    let mut h = FastHasher::default();
    h.write(bytes);
    h.finish() as usize
}

/// Immutable-capacity wait-free open-addressing symbol index (0 = empty, id > 0 = symbol).
/// Writers hold `table().lock()` and only transition slots from `0 -> id` (Release)
/// after `store_spelling` and `MAX_ID` have been published. On resize, a new 2x map
/// is populated and published via `READ_MAP` (Release); older maps remain live for
/// the process lifetime (matching `Page` and interned spellings) so concurrent
/// readers never lock or reclaim.
struct ReadMap {
    slots: Box<[AtomicU32]>,
    mask: usize,
}

static READ_MAP: AtomicPtr<ReadMap> = AtomicPtr::new(ptr::null_mut());

impl ReadMap {
    fn with_capacity(cap: usize) -> Self {
        debug_assert!(cap.is_power_of_two() && cap >= 2);
        let slots: Box<[AtomicU32]> = (0..cap).map(|_| AtomicU32::new(0)).collect();
        Self { slots, mask: cap - 1 }
    }

    #[inline]
    fn get_hashed(&self, bytes: &[u8], hash: usize) -> Option<u32> {
        let mut idx = hash & self.mask;
        loop {
            let id = self.slots[idx].load(Ordering::Acquire);
            if id == 0 {
                return None;
            }
            if lookup_bytes(id) == bytes {
                return Some(id);
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

#[inline]
fn read_lookup_hashed(bytes: &[u8], hash: usize) -> Option<u32> {
    let ptr = READ_MAP.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Every published `ReadMap` lives for `'static`.
    unsafe { (&*ptr).get_hashed(bytes, hash) }
}

/// Compact 4-byte-per-slot open-addressing intern index backed by a wait-free `ReadMap`.
struct SymSet {
    current: Option<&'static ReadMap>,
    len: usize,
}

impl SymSet {
    fn new() -> Self {
        Self { current: None, len: 0 }
    }

    #[inline]
    fn get_hashed(&self, bytes: &[u8], hash: usize) -> Option<u32> {
        self.current?.get_hashed(bytes, hash)
    }

    #[cold]
    #[inline(never)]
    fn grow_and_insert(&mut self, hash: usize, id: u32) {
        let new_cap = self.current.map_or(256, |m| m.slots.len() * 2);
        let next = ReadMap::with_capacity(new_cap);
        if let Some(old) = self.current {
            for slot in &old.slots {
                let old_id = slot.load(Ordering::Relaxed);
                if old_id != 0 {
                    let mut idx = hash_bytes(lookup_bytes(old_id)) & next.mask;
                    while next.slots[idx].load(Ordering::Relaxed) != 0 {
                        idx = (idx + 1) & next.mask;
                    }
                    next.slots[idx].store(old_id, Ordering::Relaxed);
                }
            }
        }
        let mut idx = hash & next.mask;
        while next.slots[idx].load(Ordering::Relaxed) != 0 {
            idx = (idx + 1) & next.mask;
        }
        next.slots[idx].store(id, Ordering::Relaxed);
        let leaked: &'static ReadMap = Box::leak(Box::new(next));
        self.current = Some(leaked);
        READ_MAP.store(ptr::from_ref(leaked).cast_mut(), Ordering::Release);
        self.len += 1;
    }

    #[inline]
    fn insert_hashed(&mut self, hash: usize, id: u32) {
        let Some(map) = self.current else {
            self.grow_and_insert(hash, id);
            return;
        };
        if (self.len + 1) * 10 >= map.slots.len() * 7 {
            self.grow_and_insert(hash, id);
            return;
        }
        let mut idx = hash & map.mask;
        while map.slots[idx].load(Ordering::Relaxed) != 0 {
            idx = (idx + 1) & map.mask;
        }
        map.slots[idx].store(id, Ordering::Release);
        self.len += 1;
    }
}

struct InternTable {
    map: SymSet,
    next_id: u32,
    empty_admitted: bool,
}

impl InternTable {
    fn new() -> Self {
        Self {
            map: SymSet::new(),
            next_id: 1,
            empty_admitted: false,
        }
    }

    fn count(&self) -> usize {
        self.map.len + usize::from(self.empty_admitted)
    }
}

fn table() -> &'static Mutex<InternTable> {
    static TABLE: OnceLock<Mutex<InternTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(InternTable::new()))
}

static SPELLING_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Attribution of newly interned spellings. Unscoped work includes parsing
/// by embedders, transport decoding and work outside the evaluator thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpellingUsage {
    pub count: usize,
    pub bytes: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Source { Unscoped, Local, Remote, Replay }
thread_local! {
    static SOURCE: std::cell::Cell<Source> = const { std::cell::Cell::new(Source::Unscoped) };
}
pub(crate) struct Scope(Source);
impl Drop for Scope {
    fn drop(&mut self) { SOURCE.with(|s| s.set(self.0)); }
}
pub(crate) fn scope(source: Source) -> Scope {
    Scope(SOURCE.with(|s| {
        let old = s.get();
        if !matches!(old, Source::Replay) { s.set(source); }
        old
    }))
}
use Ordering::Relaxed;
static COUNTS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static BYTES: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

impl Sym {
    /// Process totals by first insertion, ordered unscoped, local evaluation,
    /// remote evaluation, replay. Counts include failed requests.
    pub fn spelling_usage() -> [SpellingUsage; 4] {
        let _guard = table().lock().unwrap_or_else(PoisonError::into_inner);
        std::array::from_fn(|i| SpellingUsage {
            count: COUNTS[i].load(Relaxed), bytes: BYTES[i].load(Relaxed),
        })
    }

    /// Opt-in admission for an embedding application. Existing spellings
    /// are always reusable. Recovery uses the ordinary unrestricted path.
    pub fn try_intern(bytes: &[u8], max_count: usize, max_bytes: usize) -> Option<Self> {
        if bytes.is_empty() {
            if EMPTY_ADMITTED.load(Ordering::Acquire) {
                return Some(Self(0));
            }
            return Self::intern(bytes, 0, Some((max_count, max_bytes)));
        }
        let hash = hash_bytes(bytes);
        if let Some(id) = read_lookup_hashed(bytes, hash) {
            return Some(Self(id));
        }
        Self::intern(bytes, hash, Some((max_count, max_bytes)))
    }

    pub(crate) fn stats() -> [i64; 2] {
        let symbols = table().lock().unwrap_or_else(PoisonError::into_inner);
        [symbols.count() as i64, SPELLING_BYTES.load(Relaxed) as i64]
    }

    /// Strict upper bound on all symbol IDs published so far (`sym.id() < Sym::max_id()`).
    #[inline(always)]
    pub(crate) fn max_id() -> usize {
        MAX_ID.load(Ordering::Acquire) as usize
    }

    /// Compact 32-bit process-local symbol ID (`0` is the empty/null symbol).
    #[inline(always)]
    pub(crate) fn raw_id(self) -> u32 {
        self.0
    }

    /// Reconstruct a symbol from an ID previously observed in this process.
    #[inline(always)]
    pub(crate) fn from_raw(id: u32) -> Self {
        debug_assert!((id as usize) < Self::max_id());
        Self(id)
    }

    /// The symbol with this byte spelling, interning it on first use.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            if EMPTY_ADMITTED.load(Ordering::Acquire) {
                return Self(0);
            }
            return Self::intern(bytes, 0, None).expect("unrestricted admission");
        }
        let hash = hash_bytes(bytes);
        if let Some(id) = read_lookup_hashed(bytes, hash) {
            return Self(id);
        }
        Self::intern(bytes, hash, None).expect("unrestricted admission")
    }

    #[cold]
    #[inline(never)]
    fn intern(bytes: &[u8], hash: usize, budget: Option<(usize, usize)>) -> Option<Self> {
        let mut table = table().lock().unwrap_or_else(PoisonError::into_inner);
        Self::intern_locked(&mut table, bytes, hash, budget)
    }

    /// Append a small batch of already parsed spellings. Avoids taking the
    /// global symbol lock whenever every spelling is already interned.
    pub(crate) fn append_interned(words: &[&[u8]], out: &mut Vec<Self>) {
        out.reserve(words.len());
        let mut i = 0;
        let map_ptr = READ_MAP.load(Ordering::Acquire);
        if !map_ptr.is_null() {
            // SAFETY: Published `ReadMap` allocations live for `'static`.
            let map = unsafe { &*map_ptr };
            while i < words.len() {
                let word = words[i];
                if word.is_empty() {
                    if EMPTY_ADMITTED.load(Ordering::Acquire) {
                        out.push(Self(0));
                        i += 1;
                        continue;
                    }
                    break;
                }
                let hash = hash_bytes(word);
                if let Some(id) = map.get_hashed(word, hash) {
                    out.push(Self(id));
                    i += 1;
                } else {
                    break;
                }
            }
        }
        if i == words.len() {
            return;
        }
        let mut table = table().lock().unwrap_or_else(PoisonError::into_inner);
        for &word in &words[i..] {
            let hash = if word.is_empty() { 0 } else { hash_bytes(word) };
            out.push(
                Self::intern_locked(&mut table, word, hash, None).expect("unrestricted admission"),
            );
        }
    }

    fn intern_locked(
        table: &mut InternTable,
        bytes: &[u8],
        hash: usize,
        budget: Option<(usize, usize)>,
    ) -> Option<Self> {
        if bytes.is_empty() {
            if table.empty_admitted {
                return Some(Self(0));
            }
            if let Some((count, limit)) = budget
                && (table.count() >= count || SPELLING_BYTES.load(Relaxed) > limit)
            {
                return None;
            }
            table.empty_admitted = true;
            let i = SOURCE.with(|s| s.get() as usize);
            COUNTS[i].fetch_add(1, Relaxed);
            EMPTY_ADMITTED.store(true, Ordering::Release);
            return Some(Self(0));
        }
        if let Some(id) = table.map.get_hashed(bytes, hash) {
            return Some(Self(id));
        }
        if let Some((count, limit)) = budget
            && (table.count() >= count || SPELLING_BYTES.load(Relaxed).checked_add(bytes.len())? > limit)
        {
            return None;
        }
        let id = table.next_id;
        assert!(id != u32::MAX, "symbol table exhausted u32 capacity");
        let leaked: &'static [u8] = Box::leak(bytes.to_vec().into_boxed_slice());
        store_spelling(id, leaked);
        table.next_id = id + 1;
        MAX_ID.store(table.next_id, Ordering::Release);
        SPELLING_BYTES.fetch_add(leaked.len(), Relaxed);
        let i = SOURCE.with(|s| s.get() as usize);
        COUNTS[i].fetch_add(1, Relaxed);
        BYTES[i].fetch_add(leaked.len(), Relaxed);
        table.map.insert_hashed(hash, id);
        Some(Self(id))
    }

    /// The symbol with this UTF-8 spelling, interning it on first use.
    pub fn new(text: &str) -> Self {
        Self::from_bytes(text.as_bytes())
    }

    #[inline]
    pub fn as_bytes(self) -> &'static [u8] {
        lookup_bytes(self.0)
    }

    /// The symbol's spelling as UTF-8, when it is valid UTF-8.
    pub fn as_utf8(self) -> Option<&'static str> {
        std::str::from_utf8(self.as_bytes()).ok()
    }

    /// The symbol's spelling formatted as text, replacing invalid UTF-8 bytes
    /// with U+FFFD for display only.
    pub fn to_str_lossy(self) -> Cow<'static, str> {
        String::from_utf8_lossy(self.as_bytes())
    }

    /// Reversible spelling for UTF-8 maps and table column schemas. Keep dots
    /// and valid text intact. NUL introduces one literal byte, including NUL.
    pub fn name_key(self) -> Cow<'static, str> {
        if let Some(text) = self.as_utf8() && !text.contains('\0') {
            return Cow::Borrowed(text);
        }
        let mut key = String::new();
        for chunk in self.as_bytes().utf8_chunks() {
            for c in chunk.valid().chars() {
                if c == '\0' { key.push('\0'); }
                key.push(c);
            }
            for &byte in chunk.invalid() {
                key.push('\0');
                key.push(char::from(byte));
            }
        }
        Cow::Owned(key)
    }

    /// Convert a `name_key` spelling back to its q symbol, including for
    /// table schemas and log records.
    pub fn from_name_key(key: &str) -> Self {
        if !key.contains('\0') { return Self::new(key); }
        let mut bytes = Vec::with_capacity(key.len());
        let mut chars = key.chars();
        while let Some(c) = chars.next() {
            if c == '\0' {
                if let Some(byte) = chars.next() { bytes.push(byte as u8); }
            } else {
                bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
        }
        Self::from_bytes(&bytes)
    }

    /// The process-local identity of this spelling.
    #[inline(always)]
    pub fn id(self) -> usize {
        self.0 as usize
    }

    /// The empty symbol, q's symbol null.
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0 == 0
    }

    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub fn len(self) -> usize {
        if self.0 == 0 { 0 } else { self.as_bytes().len() }
    }

    #[inline]
    pub fn starts_with_byte(self, byte: u8) -> bool {
        self.0 != 0 && self.as_bytes().first() == Some(&byte)
    }

    #[inline]
    pub fn eq_str(self, text: &str) -> bool {
        self.as_bytes() == text.as_bytes()
    }
}

impl Hash for Sym {
    #[inline(always)]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialOrd for Sym {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Symbols order by raw byte spelling.
impl Ord for Sym {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self.0 == other.0 {
            std::cmp::Ordering::Equal
        } else {
            self.as_bytes().cmp(other.as_bytes())
        }
    }
}

impl fmt::Display for Sym {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_str_lossy())
    }
}

impl fmt::Debug for Sym {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}", self.to_str_lossy())
    }
}

impl From<&[u8]> for Sym {
    fn from(bytes: &[u8]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl From<&str> for Sym {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Sym {
    fn from(text: String) -> Self {
        Self::new(&text)
    }
}

impl From<&String> for Sym {
    fn from(text: &String) -> Self {
        Self::new(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_spelling_has_one_identity() {
        assert_eq!(size_of::<Sym>(), 4);
        let a = Sym::new("A");
        let again = Sym::new(&String::from("A"));
        assert_eq!(a.id(), again.id());
        assert!(std::ptr::eq(a.as_bytes(), again.as_bytes()));
        assert_ne!(a, Sym::new("B"));
        assert!(Sym::new("").is_null());
        assert!(Sym::new("a") > Sym::new("B"), "symbols order by spelling");

        let x80 = Sym::from_bytes(&[0x80]);
        let xff = Sym::from_bytes(&[0xff]);
        assert_ne!(x80, xff);
        assert_eq!(x80.as_bytes(), &[0x80]);
        assert_eq!(xff.as_bytes(), &[0xff]);
        assert_eq!(x80, Sym::from_bytes(&[0x80]));
        assert!(x80 < xff);
    }

    #[test]
    fn paged_interner_survives_page_boundaries_and_resizes() {
        let syms: Vec<Sym> = (0..5000)
            .map(|i| Sym::new(&format!("paged_sym_test_{i}")))
            .collect();
        for (i, &s) in syms.iter().enumerate() {
            let expected = format!("paged_sym_test_{i}");
            assert_eq!(s.as_bytes(), expected.as_bytes());
            assert_eq!(Sym::new(&expected), s);
        }
    }

    #[test]
    fn concurrent_wait_free_reads_and_resizes_preserve_unique_ids() {
        let seeded: Vec<(String, Sym)> = (0..256)
            .map(|i| {
                let name = format!("wf_seed_{i}");
                let sym = Sym::new(&name);
                (name, sym)
            })
            .collect();
        let seeded = std::sync::Arc::new(seeded);
        let mut handles = Vec::new();
        for tid in 0..8usize {
            let seeded = std::sync::Arc::clone(&seeded);
            handles.push(std::thread::spawn(move || {
                let mut local = Vec::with_capacity(512);
                for round in 0..512usize {
                    let (ref name, expected) = seeded[(round + tid * 13) % seeded.len()];
                    assert_eq!(Sym::from_bytes(name.as_bytes()), expected);
                    let fresh = format!("wf_dyn_{tid}_{round}");
                    let sym = Sym::new(&fresh);
                    assert_eq!(sym.as_bytes(), fresh.as_bytes());
                    local.push((fresh, sym));
                }
                let words: Vec<&[u8]> = local.iter().map(|(s, _)| s.as_bytes()).collect();
                let mut batch = Vec::new();
                Sym::append_interned(&words, &mut batch);
                for ((_, expected), got) in local.iter().zip(batch) {
                    assert_eq!(*expected, got);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
    }
}

#[test]
fn spelling_admission_keeps_raw_identity_and_nested_attribution() {
    let name = b"review-raw-\xff-unique";
    assert!(Sym::try_intern(name, 0, 0).is_none());
    let before = Sym::spelling_usage()[3];
    let _outer = scope(Source::Replay);
    let _inner = scope(Source::Remote);
    let sym = Sym::from_bytes(name);
    assert_eq!(Sym::try_intern(name, 0, 0), Some(sym));
    assert!(Sym::spelling_usage()[3].bytes >= before.bytes + name.len());
}
