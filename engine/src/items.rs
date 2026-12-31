//! Column buffers: shared between values, copied on first write, and
//! optionally a read-only view into a mapped file.
use std::{any::Any, fmt, ops::Deref, sync::{Arc, OnceLock}};

mod narrow;
pub(crate) use narrow::ByteScan;

/// Only allocate the index structures for buffers that actually use them.
/// Scanning a column must not evict the separate first-position lookup.
#[derive(Default)]
struct Indexes {
    lookup: OnceLock<Arc<dyn Any + Send + Sync>>,
    narrow: narrow::Narrow,
    symbols: OnceLock<crate::sym::SymSpan>,
}

type IndexCell = Arc<OnceLock<Arc<Indexes>>>;

/// A vector attribute: a property of the data that q checks when it is set
/// and that lookups may rely on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Attr {
    #[default]
    None,
    /// `s#`: items ascend.
    Sorted,
    /// `u#`: items are distinct.
    Unique,
    /// `p#`: equal items are adjacent.
    Parted,
    /// `g#`: grouped; no constraint on the data.
    Grouped,
}

impl Attr {
    /// The attribute byte used on the wire and in files.
    pub fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Sorted => 1,
            Self::Unique => 2,
            Self::Parted => 3,
            Self::Grouped => 4,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::None,
            1 => Self::Sorted,
            2 => Self::Unique,
            3 => Self::Parted,
            4 => Self::Grouped,
            _ => return None,
        })
    }

    /// The letter q writes before `#`, or "" for none.
    pub fn letter(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Sorted => "s",
            Self::Unique => "u",
            Self::Parted => "p",
            Self::Grouped => "g",
        }
    }

    pub fn from_letter(letter: &str) -> Option<Self> {
        Some(match letter {
            "" => Self::None,
            "s" => Self::Sorted,
            "u" => Self::Unique,
            "p" => Self::Parted,
            "g" => Self::Grouped,
            _ => return None,
        })
    }
}

/// Bytes that stay readable while any view holds them: a memory-mapped
/// file, or bytes read into memory.
///
/// # Safety
/// Every call must expose exactly the same address, length and immutable
/// contents until the last owner releases the region. File writers must
/// publish replacements without modifying a live mapping in place.
pub unsafe trait Region: Send + Sync {
    fn bytes(&self) -> &[u8];
}

// SAFETY: the Arc only exposes shared access to this owned byte buffer.
unsafe impl Region for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

mod sealed {
    pub trait Element {}
    impl Element for u8 {}
    impl Element for i16 {}
    impl Element for i32 {}
    impl Element for i64 {}
    impl Element for f32 {}
    impl Element for f64 {}
    impl Element for [u8; 16] {}
}

/// Nonempty fixed-width types for which every bit pattern is valid.
///
/// ```compile_fail
/// #[derive(Copy, Clone)]
/// struct Invalid(bool);
/// impl krustdb_engine::items::Plain for Invalid {}
/// ```
pub trait Plain: sealed::Element + Copy + Send + Sync + 'static {}
impl Plain for u8 {}
impl Plain for i16 {}
impl Plain for i32 {}
impl Plain for i64 {}
impl Plain for f32 {}
impl Plain for f64 {}
impl Plain for [u8; 16] {}

#[derive(Clone)]
struct OwnedBuffer<T>(Vec<T>);

impl<T> Drop for OwnedBuffer<T> {
    fn drop(&mut self) {
        let bytes = self.0.capacity() * size_of::<T>();
        drop(std::mem::take(&mut self.0));
        crate::memory::released_allocation(bytes);
    }
}

enum Store<T> {
    Owned(Arc<OwnedBuffer<T>>),
    /// `len` items starting `offset` bytes into the region.
    Mapped { region: Arc<dyn Region>, offset: usize, len: usize },
}

impl<T> Clone for Store<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Owned(items) => Self::Owned(Arc::clone(items)),
            Self::Mapped { region, offset, len } => Self::Mapped { region: Arc::clone(region), offset: *offset, len: *len },
        }
    }
}

/// The items of one column. Clones share storage; the first write through
/// `make_mut` copies it if another holder remains, and clears the
/// attribute, which the write may have broken. An index derived from the
/// items lives with them: clones that share the items share it, and any
/// write discards it.
pub struct Items<T> {
    store: Store<T>,
    attr: Attr,
    /*
     * Set only after validating this immutable sequence in Column::extend.
     * External with_attr and restored metadata cannot authorize a tail check.
     */
    sorted_checked: bool,
    index: IndexCell,
}

impl<T> Clone for Items<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone(), attr: self.attr, sorted_checked: self.sorted_checked, index: Arc::clone(&self.index) }
    }
}

impl<T: Clone> Items<T> {
    pub fn attr(&self) -> Attr {
        self.attr
    }

    /// The same items with a different attribute. Callers check that the
    /// data has the property.
    pub fn with_attr(mut self, attr: Attr) -> Self {
        self.sorted_checked &= attr == Attr::Sorted;
        self.attr = attr;
        self
    }

    pub(crate) fn sorted_checked(&self) -> bool { self.sorted_checked }

    pub(crate) fn retain_sorted_proof(&mut self) {
        debug_assert_eq!(self.attr, Attr::Sorted);
        self.sorted_checked = true;
    }

    /// Whether these items are a view into a mapped region.
    pub fn is_mapped(&self) -> bool {
        matches!(self.store, Store::Mapped { .. })
    }

    /// Like copying a flat result, without copying its immutable bytes. Give
    /// the new sequence its own logical reference count (-16!), retaining
    /// any existing derived index until the first write to either sequence.
    pub(crate) fn fork_result(&self) -> Self {
        Self { store: self.store.clone(), attr: self.attr, sorted_checked: self.sorted_checked, index: Arc::new((*self.index).clone()) }
    }

    /// Like an ordered gather, start without attributes or derived indexes.
    /// The validated parent mapping proves alignment and backing lifetime
    /// for any checked subslice. Owned storage is copied exactly once.
    pub(crate) fn contiguous(&self, range: std::ops::Range<usize>) -> Self {
        match &self.store {
            Store::Owned(values) => values.0[range].to_vec().into(),
            Store::Mapped { region, offset, len } => {
                assert!(range.start <= range.end && range.end <= *len);
                let offset = range.start.checked_mul(size_of::<T>())
                    .and_then(|start| offset.checked_add(start)).expect("validated parent range");
                let store = Store::Mapped { region: region.clone(), offset, len: range.len() };
                Self { store, attr: Attr::None, sorted_checked: false, index: IndexCell::default() }
            }
        }
    }

    /// Copy at most two slices for the first period, then double the
    /// initialized prefix. A tiny source can fill a large result without
    /// allocating row positions or doing division per element.
    pub(crate) fn cycled(
        &self,
        start: usize,
        len: usize,
    ) -> Result<Vec<T>, std::collections::TryReserveError> {
        assert!(start <= self.len() && (len == 0 || !self.is_empty()));
        let mut out = Vec::new();
        out.try_reserve_exact(len)?;
        let first = (self.len() - start).min(len);
        out.extend_from_slice(&self[start..start + first]);
        out.extend_from_slice(&self[..start.min(len - first)]);
        while out.len() < len {
            let n = out.len().min(len - out.len());
            out.extend_from_within(..n);
        }
        Ok(out)
    }

    pub(crate) fn owners(&self) -> usize {
        /*
         * A region may contain several separate views. The index cell is
         * shared only by clones of this particular item sequence.
         */
        Arc::strong_count(&self.index)
    }

    pub(crate) fn touch_mapped(&self) {
        if let Store::Mapped { region, offset, len } = &self.store {
            let bytes = &region.bytes()[*offset..*offset + len * size_of::<T>()];
            for page in bytes.chunks(4096) {
                std::hint::black_box(page[0]);
            }
            // An unaligned view may end on the following virtual page.
            if let Some(last) = bytes.last() { std::hint::black_box(*last); }
        }
    }

    /// The index of type `I` derived from these items, built by `build` on
    /// first use and kept until the items change.
    pub fn cached<I: Any + Send + Sync>(&self, build: impl FnOnce() -> I) -> Arc<I> {
        let lookup = &self.index.get_or_init(Default::default).lookup;
        if let Some(stored) = lookup.get() {
            // Another kind of index may be cached; this one is then not kept.
            return Arc::clone(stored).downcast::<I>().unwrap_or_else(|_| Arc::new(build()));
        }
        let built = Arc::new(build());
        let _ = lookup.set(Arc::clone(&built) as Arc<dyn Any + Send + Sync>);
        built
    }

    pub(crate) fn set_rows(&mut self, rows: &[usize], values: &[T])
    where
        T: Copy,
    {
        assert_eq!(rows.len(), values.len());
        if rows.is_empty() {
            return;
        }
        let out = self.make_mut();
        for (&row, &value) in rows.iter().zip(values) {
            out[row] = value;
        }
    }

    /// Writable items, copied first if shared or mapped. The attribute is
    /// cleared, and any derived index discarded.
    pub fn make_mut(&mut self) -> &mut Vec<T> {
        self.sorted_checked = false;
        self.attr = Attr::None;
        if let Some(cell) = Arc::get_mut(&mut self.index) {
            cell.take();
        } else {
            self.index = IndexCell::default();
        }
        if let Store::Mapped { .. } = self.store {
            self.store = Store::Owned(Arc::new(OwnedBuffer(self.to_vec())));
        }
        match &mut self.store {
            Store::Owned(items) => &mut Arc::make_mut(items).0,
            Store::Mapped { .. } => unreachable!("copied above"),
        }
    }
}

impl Items<crate::Sym> {
    /// The observed interval is immutable until make_mut detaches the
    /// shared indexes. Small global domains need no extra pass or metadata.
    pub(crate) fn sym_span(&self) -> crate::sym::SymSpan {
        use crate::sym::SymSpan;
        let global = SymSpan::global();
        if global.slots <= 8192 {
            return global;
        }
        let indexes = self.index.get_or_init(Default::default);
        *indexes.symbols.get_or_init(|| SymSpan::for_column(self))
    }
}

impl<T: Plain> Items<T> {
    /// A view of `len` items at `offset` in `region`, or a copy when the
    /// items there are not aligned for `T`.
    pub fn mapped(region: Arc<dyn Region>, offset: usize, len: usize) -> Self {
        Self::try_mapped(region, offset, len).expect("mapped extent outside region")
    }

    /// Check the full byte extent before creating a view. An empty view
    /// may start exactly at the end of the region.
    pub fn try_mapped(region: Arc<dyn Region>, offset: usize, len: usize) -> Option<Self> {
        let end = offset.checked_add(len.checked_mul(size_of::<T>())?)?;
        let bytes = region.bytes().get(offset..end)?;
        if (bytes.as_ptr() as usize).is_multiple_of(align_of::<T>()) {
            return Some(Self { store: Store::Mapped { region, offset, len }, attr: Attr::None, sorted_checked: false, index: IndexCell::default() });
        }
        Some(Self::copy_native(bytes))
    }

    /// Copy complete native-endian items from a possibly unaligned byte slice.
    pub(crate) fn copy_native(bytes: &[u8]) -> Self {
        assert!(bytes.len().is_multiple_of(size_of::<T>()));
        let count = bytes.len() / size_of::<T>();
        let mut items = Vec::<T>::with_capacity(count);
        /*
         * SAFETY: The fresh allocation has room for all bytes and does not
         * overlap the source. Copying u8 needs no source alignment. Plain is
         * sealed to nonzero-size types for which every bit pattern is valid.
         */
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), items.as_mut_ptr().cast(), bytes.len());
            items.set_len(count);
        }
        items.into()
    }
}

impl<T> Deref for Items<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match &self.store {
            Store::Owned(items) => &items.0,
            Store::Mapped { region, offset, len } => {
                let bytes = &region.bytes()[*offset..];
                /*
                 * SAFETY: `mapped` only builds this for `Plain` types, checked
                 * the alignment, and the region outlives this borrow.
                 */
                unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<T>(), *len) }
            }
        }
    }
}

impl<T> Default for Items<T> {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl<T> From<Vec<T>> for Items<T> {
    fn from(items: Vec<T>) -> Self {
        Self { store: Store::Owned(Arc::new(OwnedBuffer(items))), attr: Attr::None, sorted_checked: false, index: IndexCell::default() }
    }
}

impl<T> FromIterator<T> for Items<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}

impl<T: Clone> Items<T> {
    /// The items as an owned vector, without copying when this is the only
    /// holder of owned storage.
    pub fn into_vec(self) -> Vec<T> {
        match self.store {
            Store::Owned(items) => match Arc::try_unwrap(items) {
                Ok(mut owned) => std::mem::take(&mut owned.0),
                Err(shared) => shared.0.clone(),
            },
            Store::Mapped { .. } => self.to_vec(),
        }
    }
}

impl<T: Clone> IntoIterator for Items<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Items<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<T: PartialEq> PartialEq for Items<T> {
    fn eq(&self, other: &Self) -> bool {
        self.attr == other.attr && **self == **other
    }
}

impl<T: Eq> Eq for Items<T> {}

impl<T: fmt::Debug> fmt::Debug for Items<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.attr != Attr::None {
            write!(f, "{}#", self.attr.letter())?;
        }
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_copy_shared_items_and_clear_the_attribute() {
        let original: Items<i64> = vec![1, 2, 3].into();
        let original = original.with_attr(Attr::Sorted);
        let mut alias = original.clone();
        alias.make_mut()[0] = 9;
        assert_eq!(&*original, &[1, 2, 3]);
        assert_eq!(original.attr(), Attr::Sorted);
        assert_eq!((&*alias, alias.attr()), (&[9, 2, 3][..], Attr::None));
    }

    #[test]
    fn mapped_extents_are_checked_before_borrow() {
        let bytes: Arc<dyn Region> = Arc::new(vec![0u8; 9]);
        for (start, count) in [(0, usize::MAX / 8 + 1), (usize::MAX, 1), (10, 0), (2, 1)] {
            assert!(Items::<i64>::try_mapped(bytes.clone(), start, count).is_none());
        }
        let offset = usize::from((bytes.bytes().as_ptr() as usize).is_multiple_of(8));
        let copy = Items::<i64>::try_mapped(bytes.clone(), offset, 1).unwrap();
        assert!(!copy.is_mapped());
        assert_eq!(&*copy, &[0]);
        assert!(Items::<i64>::mapped(bytes, 9, 0).is_empty());
    }

    #[test]
    fn unaligned_extents_preserve_native_bits_and_detach() {
        let bits = [
            0x8000_0000_0000_0000_u64,
            0x7ff8_0000_0000_0001,
            0xfff0_0000_0000_0000,
        ];
        for offset in 0..size_of::<f64>() {
            let mut buffer = vec![0x92; offset];
            buffer.extend(bits.into_iter().flat_map(u64::to_ne_bytes));
            buffer.push(0x37);
            let aligned = (buffer.as_ptr() as usize + offset).is_multiple_of(align_of::<f64>());
            let source: Arc<dyn Region> = Arc::new(buffer);
            let mut data = Items::<f64>::try_mapped(source.clone(), offset, bits.len()).unwrap();
            assert_eq!(data.is_mapped(), aligned);
            assert!(data.iter().map(|x| x.to_bits()).eq(bits));
            let alias = data.clone();
            data.make_mut()[0] = 3.0;
            assert_eq!(alias[0].to_bits(), bits[0]);
            assert_eq!(&source.bytes()[offset..offset + 8], &bits[0].to_ne_bytes());
        }
    }

    #[test]
    fn mapped_chunks_have_distinct_indexes_and_detach_on_write() {
        let parent = Items::<u8>::mapped(Arc::new(vec![1u8, 2, 3, 4, 5]), 1, 4).with_attr(Attr::Sorted);
        let index = parent.cached(|| 1usize);
        let mut chunk = parent.contiguous(1..3);
        assert!(chunk.is_mapped());
        assert_eq!(chunk.attr(), Attr::None);
        assert_eq!(&*chunk, &[3, 4]);
        assert!(!Arc::ptr_eq(&index, &chunk.cached(|| 2usize)));
        chunk.make_mut()[0] = 9;
        assert_eq!(&*parent, &[2, 3, 4, 5]);
        assert!(!chunk.is_mapped());
    }

    #[test]
    fn a_view_keeps_its_region_alive() {
        let mut bytes = vec![0u8; 8];
        bytes.extend(7i64.to_le_bytes());
        let region: Arc<dyn Region> = Arc::new(bytes);
        let view: Items<i64> = Items::mapped(Arc::clone(&region), 8, 1);
        drop(region);
        assert!(view.is_mapped());
        assert_eq!(&*view, &[7]);
        let mut copy = view.clone();
        copy.make_mut().push(8);
        assert!(!copy.is_mapped());
        assert_eq!(&*view, &[7]);
    }
}

#[test]
fn unique_and_shared_index_invalidation() {
    let mut x: Items<i64> = vec![2].into();
    let index = x.cached(|| x[0]);
    x.make_mut()[0] = 3;
    assert_eq!(*index, 2);
    assert_eq!(*x.cached(|| x[0]), 3);
    let sibling = x.clone().with_attr(Attr::Unique);
    x.make_mut().push(3);
    assert_eq!(*sibling.cached(|| 0i64), 3);
    assert_eq!(sibling.attr(), Attr::Unique);
    assert_eq!(&*sibling, &[3]);
    assert_eq!(*x.cached(|| 6i64), 6);
}
