//! Adaptive inputs for large dictionaries without a persistent index.
//! A trigram identifies complete tiles of four neighboring spellings.
//! Longer positive probes still search those bytes and scan all row IDs.
//! Sparse code maps instead retain every physical ID and every offset.
//! Neither representation stores the final selection or any aggregates.
use super::{Archive, Dictionary, Numbers, Page};
use memchr::memmem::Finder;
use std::sync::Arc;

const TILE: usize = 4;

pub(super) struct Tiles {
    data: Input,
    pub(super) age: u64,
}

enum Input {
    Tiles([u8; 3], Arc<Page>),
    Sparse(Arc<SparseCodes>),
}

impl Tiles {
    pub(super) fn size(&self) -> usize {
        match &self.data {
            Input::Tiles(_, page) => page.size(),
            Input::Sparse(codes) => codes.offsets.len() * 4 + codes.values.capacity() * 8,
        }
    }
}

// A lossless, sparse version of the entire row-to-dictionary vector.
// The common ID names an empty spelling. Preserve every other ID,
// even a second spelling of the empty string. Never retain a selection.
pub(super) struct SparseCodes {
    empty: u32,
    offsets: crate::Items<i32>,
    values: Vec<(u32, u32)>,
}

impl SparseCodes {
    pub(super) fn build(page: &Page, rows: usize, budget: usize) -> Option<Self> {
        let dict = page.text.as_ref()?;
        let empty = dict.offsets.windows(2).position(|w| w[0] == w[1])? as u32;
        let limit = (budget.checked_sub(dict.offsets.len() * 4)? / 8).min(rows * 2 / 3);
        let mut values = Vec::with_capacity(dict.len().min(limit));
        macro_rules! visit {
            ($xs:expr) => {
                for (i, &id) in $xs.iter().enumerate() {
                    let id = id as u32;
                    if id == empty { continue; }
                    if values.len() == limit { return None; }
                    values.push((i as u32, id));
                }
            };
        }
        match &page.values {
            Numbers::Byte(xs) => visit!(xs),
            Numbers::Short(xs) => visit!(xs),
            Numbers::Int(xs) => visit!(xs),
            Numbers::Long(xs) => visit!(xs),
        }
        values.shrink_to_fit();
        Some(Self { empty, offsets: dict.offsets.clone(), values })
    }

    pub(super) fn nonempty(&self) -> Vec<u32> {
        let mut rows = Vec::with_capacity(self.values.len());
        for &(row, id) in &self.values {
            let i = id as usize;
            if self.offsets[i] != self.offsets[i + 1] { rows.push(row); }
        }
        rows
    }

    pub(super) fn select(&self, rows: usize, selected: &mut Vec<u32>) -> Page {
        let mut values = vec![0i32; rows];
        selected.retain(|&i| {
            let id = self.values.binary_search_by_key(&i, |&(row, _)| row)
                .map_or(self.empty, |j| self.values[j].1) as usize;
            values[i as usize] = id as i32;
            self.offsets[id] != self.offsets[id + 1]
        });
        let text = Dictionary { offsets: self.offsets.clone(), bytes: None };
        Page::from_validated(Numbers::Int(values.into()), Some(text))
    }
}

impl Archive {
    pub(super) fn tiled_probe(&self, needle: &[u8]) -> bool {
        if self.index.is_some() || self.constrained || needle.len() < 6 { return false; }
        let n = self.rows.iter().sum::<usize>();
        self.cache_limit >= n && self.cache_limit < n.saturating_mul(32)
    }

    pub(super) fn tile_input(&mut self, key: (usize, usize), needle: &[u8]) -> Option<Arc<Page>> {
        let cached = self.tiles.get_mut(&key)?;
        let Input::Tiles(gram, page) = &cached.data else { return None; };
        if !needle.windows(3).any(|g| g == gram) { return None; }
        cached.age = self.tick;
        Some(page.clone())
    }

    pub(super) fn sparse_codes(&mut self, key: (usize, usize)) -> Option<Arc<SparseCodes>> {
        let cached = self.tiles.get_mut(&key)?;
        let Input::Sparse(codes) = &cached.data else { return None; };
        cached.age = self.tick;
        Some(codes.clone())
    }

    pub(super) fn cache_tiles(&mut self, key: (usize, usize), gram: [u8; 3], page: Arc<Page>) {
        self.cache_input(key, Input::Tiles(gram, page));
    }

    pub(super) fn cache_sparse(&mut self, key: (usize, usize), codes: SparseCodes) {
        self.cache_input(key, Input::Sparse(Arc::new(codes)));
    }

    fn cache_input(&mut self, key: (usize, usize), data: Input) {
        if let Some(old) = self.tiles.remove(&key) { self.used -= old.size(); }
        let entry = Tiles { data, age: self.tick };
        if self.reserve(entry.size()) { self.tiles.insert(key, entry); }
    }
}

// Prefer a discriminating gram. The estimate affects how much input is
// retained, never which spellings can pass a comparison.
fn choose(needle: &[u8], bytes: &[u8]) -> Option<[u8; 3]> {
    let stride = bytes.len().div_ceil(8).max(1);
    let (hits, _, gram) = needle.windows(3).take(8).enumerate().map(|(i, g)| {
        let finder = Finder::new(g);
        let count: usize = bytes.chunks(stride).map(|part| {
            finder.find_iter(&part[..part.len().min(8192)]).take(24).count()
        }).sum();
        (count, (2 * i + 3).abs_diff(needle.len()), g)
    }).min_by_key(|&(n, distance, _)| (n, distance))?;
    (hits < 96).then(|| gram.try_into().unwrap())
}

pub(super) fn collect(input: &Page, rows: usize, needle: &[u8], budget: usize) -> Option<([u8; 3], Page)> {
    if rows > budget || needle.len() < 6 { return None; }
    let budget = budget.min(input.size() / 2);
    let dict = input.text.as_ref()?;
    let bytes = dict.bytes.as_deref()?;
    let gram = choose(needle, bytes)?;
    let finder = Finder::new(&gram);
    let mut cursor = 0;
    let mut first = 0;
    let mut covered = 0;
    let mut size = 0;
    let mut tiles = Vec::new();
    while let Some(pos) = finder.find(&bytes[cursor..]) {
        let found = cursor + pos;
        let id = first + dict.offsets[first + 1..].partition_point(|&x| x as usize <= found);
        let lo = id / TILE * TILE;
        let hi = (lo + TILE).min(dict.len());
        cursor = dict.offsets[hi] as usize;
        first = hi;
        covered += hi - lo;
        size += cursor - dict.offsets[lo] as usize;
        let width = if covered <= u8::MAX as usize { 1 } else { 2 };
        if covered > i16::MAX as usize || covered * 4 > dict.len()
            || size + 4 * (covered + 2) + rows * width > budget
        {
            return None;
        }
        tiles.push(lo..hi);
    }
    // Code zero is a placeholder. A nonempty positive probe cannot
    // match it. Keep all other bytes, including neighboring entries
    // that need not even contain the selected gram.
    let mut ids = vec![0i16; dict.len()];
    let mut offsets = Vec::with_capacity(covered + 2);
    offsets.extend([0, 0]);
    let mut data = Vec::with_capacity(size);
    for tile in tiles {
        for i in tile {
            ids[i] = (offsets.len() - 1) as i16;
            data.extend_from_slice(dict.get(i));
            offsets.push(data.len() as i32);
        }
    }
    macro_rules! remap {
        ($xs:expr) => {
            if covered <= u8::MAX as usize {
                Numbers::Byte($xs.iter().map(|&id| ids[id as usize] as u8).collect())
            } else {
                Numbers::Short($xs.iter().map(|&id| ids[id as usize]).collect())
            }
        };
    }
    let values = match &input.values {
        Numbers::Byte(xs) => remap!(xs),
        Numbers::Short(xs) => remap!(xs),
        Numbers::Int(xs) => remap!(xs),
        Numbers::Long(xs) => remap!(xs),
    };
    let text = Dictionary { offsets: offsets.into(), bytes: Some(data.into()) };
    Some((gram, Page::from_validated(values, Some(text))))
}
