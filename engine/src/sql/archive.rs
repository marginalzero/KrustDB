//! Read-only scans over immutable, partitioned q vectors. Names are resolved
//! against the manifest. No query text is treated as a file name or q code.
mod codes;
mod execute;
mod grams;
mod index;
mod occupancy;
mod offsets;
mod ordinal;
mod plan;
mod probe;
mod runs;
mod simd;
mod stats;
mod tiles;

use crate::{Column, Items, Value, encoded::BlockCache, pool, storage};
use super::SqlResult;
use std::{collections::HashMap, fs, path::{Path, PathBuf}, sync::Arc};

type Result<T> = std::result::Result<T, String>;

/// An immutable local relation and its bounded decoded-page cache.
/// Keep the directory unchanged for the lifetime of this handle.
pub struct Archive {
    root: PathBuf,
    name: String,
    columns: Vec<(String, bool)>,
    validated_text: Vec<bool>,
    validated_parts: Vec<Vec<bool>>,
    rows: Vec<usize>,
    index: Option<index::Index>,
    statistics: Option<Vec<stats::Statistics>>,
    blocks: BlockCache,
    block_budget: usize,
    pages: HashMap<(usize, usize), (Arc<Page>, u64)>,
    codes: HashMap<usize, (codes::Cached, u64)>,
    runs: HashMap<usize, (Arc<runs::Runs>, u64)>,
    probe: Option<probe::Cached>,
    tiles: HashMap<(usize, usize), tiles::Tiles>,
    ranges: HashMap<usize, CachedRanges>,
    tick: u64,
    query_start: u64,
    capacity: usize,
    cache_limit: usize,
    constrained: bool,
    memory_target: usize,
    used: usize,
}

struct CachedRanges {
    bounds: Box<[(i64, i64)]>,
    age: u64,
}

#[derive(Clone)]
enum Numbers {
    Byte(Items<u8>),
    Short(Items<i16>),
    Int(Items<i32>),
    Long(Items<i64>),
}

impl Numbers {
    #[inline]
    fn get(&self, i: usize) -> i64 {
        match self {
            Self::Byte(xs) => i64::from(xs[i]),
            Self::Short(xs) => i64::from(xs[i]),
            Self::Int(xs) => i64::from(xs[i]),
            Self::Long(xs) => xs[i],
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Byte(xs) => xs.len(),
            Self::Short(xs) => 2 * xs.len(),
            Self::Int(xs) => 4 * xs.len(),
            Self::Long(xs) => 8 * xs.len(),
        }
    }

    // All partitions are nonempty. Check dense dictionary IDs with
    // the same vector reductions used to derive numeric block bounds.
    fn valid_ids(&self, len: usize) -> bool {
        let (lo, hi) = match self {
            Self::Byte(xs) => {
                if len > u8::MAX as usize { return true; }
                let (lo, hi) = simd::minmax_u8(xs);
                (i64::from(lo), i64::from(hi))
            }
            Self::Short(xs) => {
                let (lo, hi) = simd::minmax_i16(xs);
                (i64::from(lo), i64::from(hi))
            }
            Self::Int(xs) => {
                let (lo, hi) = simd::minmax_i32(xs);
                (i64::from(lo), i64::from(hi))
            }
            Self::Long(xs) => simd::minmax_i64(xs),
        };
        lo >= 0 && (hi as u64) < len as u64
    }
}

struct Dictionary {
    offsets: Items<i32>,
    bytes: Option<Items<u8>>,
}

impl Dictionary {
    #[inline]
    fn get(&self, id: usize) -> &[u8] {
        &self.bytes.as_ref().expect("projected text payload")[self.offsets[id] as usize..self.offsets[id + 1] as usize]
    }

    fn len(&self) -> usize { self.offsets.len() - 1 }
}

const BLOCK_ROWS: usize = 1024;

struct Page {
    values: Numbers,
    text: Option<Dictionary>,
    bounds: Option<(i64, i64)>,
    blocks: Vec<(i64, i64)>,
    // Numeric windows retain original row offsets. Only the specified
    // interval is populated. A missing range denotes a complete page.
    window: Option<std::ops::Range<usize>>,
}

impl Page {
    // Only selected rows will be read again. Recode their spellings into
    // a small, query-local dictionary and leave all other rows at zero.
    // A spelling is copied at most once, so offsets still fit in i32.
    fn sparse_text(&self, len: usize, rows: &[u32]) -> Option<Self> {
        if rows.len() > (len / 16).min(i16::MAX as usize) { return None; }
        let dict = self.text.as_ref().unwrap();
        let mut map = vec![0i16; dict.len()];
        let mut offsets = vec![0, 0];
        let mut bytes = Vec::new();
        let mut code = |i: usize| {
            let id = self.values.get(i) as usize;
            if map[id] == 0 {
                map[id] = (offsets.len() - 1) as i16;
                bytes.extend_from_slice(dict.get(id));
                offsets.push(bytes.len() as i32);
            }
            map[id]
        };
        let values = if rows.len() <= u8::MAX as usize {
            let mut ids = vec![0u8; len];
            for &i in rows { ids[i as usize] = code(i as usize) as u8; }
            Numbers::Byte(ids.into())
        } else {
            let mut ids = vec![0i16; len];
            for &i in rows { ids[i as usize] = code(i as usize); }
            Numbers::Short(ids.into())
        };
        let text = Dictionary { offsets: offsets.into(), bytes: Some(bytes.into()) };
        Some(Self { values, text: Some(text), bounds: None, blocks: Vec::new(), window: None })
    }

    fn size(&self) -> usize {
        self.values.size() + self.blocks.capacity() * size_of::<(i64, i64)>()
            + self.text.as_ref().map_or(0, |d| d.offsets.len() * 4 + d.bytes.as_ref().map_or(0, |v| v.len()))
    }

    fn load(path: &Path, rows: usize, text: bool, offsets_only: bool) -> Result<Self> {
        Self::load_with_buffer(path, rows, text, offsets_only, None)
    }

    fn vector(p: &Path) -> Result<Column> {
        match storage::load_value_in(&mut crate::fs::RealFs::scan(), p).map_err(|e| format!("{}: {e}", p.display()))? {
            Value::Vector(v) => Ok(v),
            _ => Err(format!("{}: expected a vector", p.display())),
        }
    }

    fn numbers(path: &Path, rows: usize) -> Result<Numbers> {
        Ok(match Self::vector(path)? {
            Column::Bytes(v) if v.len() == rows => Numbers::Byte(v),
            Column::Shorts(v) if v.len() == rows => Numbers::Short(v),
            Column::Ints(v) if v.len() == rows => Numbers::Int(v),
            Column::Longs(v) if v.len() == rows => Numbers::Long(v),
            _ => return Err(format!("{}: invalid physical column or row count", path.display())),
        })
    }

    fn load_with_buffer(
        path: &Path, rows: usize, text: bool, offsets_only: bool, buffer: Option<(&mut Arc<Vec<u8>>, usize)>,
    ) -> Result<Self> {
        let values = Self::numbers(path, rows)?;
        let text = if text {
            let Column::Ints(offsets) = Self::vector(&path.with_extension("off"))? else {
                return Err("invalid dictionary offsets".into());
            };
            if offsets.len() < 2 || offsets.len() > rows + 1 || offsets[0] != 0 || !offsets.is_sorted()
                || !values.valid_ids(offsets.len() - 1)
            {
                return Err("inconsistent dictionary".into());
            }
            let bytes = if offsets_only {
                None
            } else {
                let data_path = path.with_extension("str");
                let len = *offsets.last().unwrap() as usize;
                let bytes = if let Some((scratch, allowance)) = buffer && len > allowance
                    && let Some(data) = crate::encoded::byte_buffer(&mut crate::fs::RealFs::scan(), &data_path, len, scratch)
                        .map_err(|e| format!("{}: {e}", data_path.display()))?
                {
                    data
                } else {
                    let Column::Bytes(data) = Self::vector(&data_path)? else { return Err("invalid dictionary bytes".into()); };
                    data
                };
                // Check the contiguous payload in bulk. An individually
                // valid byte stream may still split a character at a
                // spelling boundary, so keep the offset check below.
                let utf8 = simdutf8::basic::from_utf8(&bytes).map_err(|_| "invalid dictionary UTF-8")?;
                if offsets.last().copied().unwrap() as usize != bytes.len()
                    || !offsets.iter().all(|&i| utf8.is_char_boundary(i as usize))
                {
                    return Err("inconsistent dictionary".into());
                }
                Some(bytes)
            };
            Some(Dictionary { offsets, bytes })
        } else {
            None
        };
        Ok(Self::from_validated(values, text))
    }

    fn from_validated(values: Numbers, text: Option<Dictionary>) -> Self {
        let mut blocks = Vec::new();
        let bounds = text.is_none().then(|| {
            fn ranges<T>(xs: &[T], blocks: &mut Vec<(i64, i64)>, limits: impl Fn(&[T]) -> (i64, i64)) -> (i64, i64) {
                if xs.len() <= BLOCK_ROWS { return limits(xs); }
                blocks.extend(xs.chunks(BLOCK_ROWS).map(limits));
                blocks.iter().copied().reduce(|(a, b), (x, y)| (a.min(x), b.max(y))).unwrap()
            }
            match &values {
                Numbers::Byte(xs) => ranges(xs, &mut blocks, |s| { let (a, b) = simd::minmax_u8(s); (i64::from(a), i64::from(b)) }),
                Numbers::Short(xs) => ranges(xs, &mut blocks, |s| { let (a, b) = simd::minmax_i16(s); (i64::from(a), i64::from(b)) }),
                Numbers::Int(xs) => ranges(xs, &mut blocks, |s| { let (a, b) = simd::minmax_i32(s); (i64::from(a), i64::from(b)) }),
                Numbers::Long(xs) => ranges(xs, &mut blocks, simd::minmax_i64),
            }
        });
        Self { values, text, bounds, blocks, window: None }
    }
}

fn identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Archive {
    // Two wide integer keys and a tagged row reference can occupy 24
    // bytes per row before accounting for filters, payloads or results.
    fn needs_bounded_scan(rows: usize, target: usize) -> bool {
        rows.saturating_mul(24) > target
    }

    /// Open an archive written in the KrustColumns1 layout. The budget
    /// limits cached input payloads, not live query scratch or results.
    pub fn open(root: &Path, cache_bytes: usize) -> Result<Self> {
        Self::open_with_memory_target(root, cache_bytes, usize::MAX)
    }

    /// Set a smaller planning target for a reader sharing memory with other
    /// workloads. This bounds cache admission and guides plan selection.
    /// It is not a hard ceiling on process memory or on individual results.
    pub fn open_with_memory_target(root: &Path, cache_bytes: usize, memory_bytes: usize) -> Result<Self> {
        if memory_bytes == 0 { return Err("memory target must be positive".into()); }
        let memory_target = memory_bytes.min(crate::memory::archive_memory());
        let path = root.join("columns");
        let manifest = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut lines = manifest.lines();
        let name = lines.next().and_then(|l| l.strip_prefix("KrustColumns1 "))
            .filter(|s| identifier(s)).ok_or("invalid column archive header")?.to_owned();
        let rows = lines.next().ok_or("missing partition sizes")?.split_whitespace()
            .map(|n| n.parse::<usize>().ok().filter(|n| (1..=1_000_000).contains(n)).ok_or("invalid partition size"))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.is_empty() || rows.len() > 4096 {
            return Err("expected 1 to 4096 partitions".into());
        }
        let constrained = Self::needs_bounded_scan(rows.iter().sum(), memory_target);
        let cache_bytes = cache_bytes.min(memory_target / 2);
        let mut columns: Vec<(String, bool)> = Vec::new();
        for line in lines {
            let (field, kind) = line.split_once(' ').ok_or("missing field type")?;
            if !identifier(field) || columns.iter().any(|(n, _)| n.eq_ignore_ascii_case(field)) {
                return Err("invalid or duplicate column".into());
            }
            columns.push((field.to_owned(), match kind {
                "long" => false,
                "text" => true,
                _ => return Err("invalid field type".into()),
            }));
        }
        if columns.is_empty() || columns.len() > 4096 {
            return Err("expected 1 to 4096 columns".into());
        }
        let index = index::Index::open(root, &manifest, columns.len(), rows.len())?;
        let statistics = stats::open(root, manifest.as_bytes(), &columns, &rows)?;
        if let (Some(index), Some(stats)) = (&index, &statistics)
            && stats.iter().zip(&index.ranges).any(|(s, r)| !s.ranges.is_empty() && s.ranges != *r)
        {
            return Err("inconsistent numeric ranges in index and statistics".into());
        }
        let block_budget = if index.is_some() { (cache_bytes / 5).min(256 << 20) } else { 0 };
        Ok(Self {
            validated_text: vec![false; columns.len()], validated_parts: vec![Vec::new(); columns.len()],
            root: root.to_owned(), name, columns, rows, index, pages: HashMap::new(), codes: HashMap::new(),
            ranges: HashMap::new(), runs: HashMap::new(), probe: None, statistics,
            tiles: HashMap::new(),
            blocks: BlockCache::new(block_budget), block_budget,
            capacity: cache_bytes - block_budget, cache_limit: cache_bytes, constrained, memory_target, used: 0, tick: 0, query_start: 0,
        })
    }

    /// Execute a single read-only SQL statement on this relation.
    pub fn query(&mut self, source: &str) -> Result<SqlResult> {
        let mut plan = plan::Plan::bind(self, source)?;
        self.query_start = self.tick;
        self.balance_cache(&plan);
        execute::query(self, &mut plan)
    }

    // Leave room for scratch when a scan may hold three or more inputs,
    // construct equality maps or transform dictionary keys. An indexed
    // narrow scan can keep using the larger share on the same handle.
    fn cache_for(&self, plan: &plan::Plan) -> usize {
        let small = self.memory_target / 16;
        if !self.constrained || self.cache_limit <= small { return self.cache_limit; }
        if plan.keys.iter().any(|key| matches!(key, plan::Scalar::Host(_))) {
            return small;
        }
        let mut cols: Vec<_> = plan.filters.iter().map(|p| p.0).collect();
        for x in &plan.keys { x.inputs(&mut cols); }
        for (i, f) in plan.fields.iter().enumerate() {
            if (plan.aggregate || plan.take > 32 || plan.order.iter().any(|&(j, _)| i == j))
                && let Some(x) = f.input()
            {
                x.inputs(&mut cols);
            }
        }
        cols.sort_unstable();
        cols.dedup();
        match (self.index.is_some(), cols.len()) {
            (true, 0..=2) => self.cache_limit,
            (false, 0..=1) => self.cache_limit.min(self.memory_target / 4),
            _ => small,
        }
    }

    // Use the ordinary multi-key plan when all of its equality vectors
    // fit. Otherwise reserve room for a complete leading integer column.
    fn prefix_budget(&self, plan: &plan::Plan, total: usize) -> Option<usize> {
        if self.index.is_some() || self.constrained || self.rows.len() < 2
            || !matches!(plan.prefix_key(), Some(plan::Scalar::Number(..)))
        {
            return None;
        }
        let n = self.rows.iter().sum::<usize>();
        let keys = n.saturating_mul(size_of::<u32>());
        (n >= 65_536 && keys <= total && keys.saturating_mul(plan.keys.len()) > total)
            .then(|| (total - keys).min(total / 16).min(32 << 20))
    }

    // Let text probes borrow space for compression blocks only while
    // that access pattern is active. Both caches share a single limit.
    fn balance_cache(&mut self, plan: &plan::Plan) {
        let total = self.cache_for(plan);
        let probe = plan.filters.iter().any(|(c, t)| {
            matches!(t, plan::Test::Contains(s, false) if s.len() >= 3) && grams::eligible(self, plan, *c)
        });
        let budget = if self.index.is_none() {
            let mixed = plan.filters.iter().any(|(_, t)| matches!(t, plan::Test::Contains(s, false) if self.tiled_probe(s)))
                && plan.filters.iter().any(|(_, t)| matches!(t, plan::Test::Text(s, true) if s.is_empty()));
            if (!plan.aggregate && plan.take <= 32)
                || (mixed && plan.filters.iter().any(|(_, t)| matches!(t, plan::Test::Contains(_, true))))
            {
                (total / 4).min(256 << 20)
            } else if mixed {
                (total / 12).min(64 << 20)
            } else { self.prefix_budget(plan, total).unwrap_or(0) }
        } else if probe {
            total - total / 3
        } else {
            (total / 5).min(256 << 20)
        };
        if budget == self.block_budget && total - budget == self.capacity { return; }
        if self.block_budget == 0 { self.blocks = BlockCache::new(budget); }
        else { self.blocks.resize(budget); }
        self.block_budget = budget;
        self.capacity = total - budget;
        self.reserve(0);
    }

    /// Drop decoded inputs. The immutable manifest, statistics and index
    /// directory remain open. Query results are never cached.
    pub fn clear(&mut self) {
        self.pages.clear();
        self.codes.clear();
        self.runs.clear();
        self.probe = None;
        self.tiles.clear();
        self.ranges.clear();
        self.validated_text.fill(false);
        for pages in &mut self.validated_parts { pages.clear(); }
        self.blocks = BlockCache::new(self.block_budget);
        self.used = 0;
    }

    pub fn cached_bytes(&self) -> usize {
        self.used + self.blocks.cached_bytes()
    }

    fn batches(&self) -> Vec<Batch> {
        self.rows.iter().map(|&len| Batch {
            len, pages: vec![None; self.columns.len()], codes: vec![None; self.columns.len()],
        }).collect()
    }

    fn reserve(&mut self, bytes: usize) -> bool {
        if bytes > self.capacity { return false; }
        if self.used > self.capacity - bytes && let Some(old) = self.probe.take() {
            self.used -= old.size();
        }
        while self.used > self.capacity - bytes {
            let page = self.pages.iter().map(|(&k, (_, t))| (*t, k)).min();
            let codes = self.codes.iter().map(|(&k, (_, t))| (*t, k)).min();
            let ranges = self.ranges.iter().map(|(&k, v)| (v.age, k)).min();
            let runs = self.runs.iter().map(|(&k, (_, t))| (*t, k)).min();
            // Do not let streaming a second column displace a compact
            // input map used by this query. All entries become eligible
            // again at the next query, before the budgets are balanced.
            let tiles = self.tiles.iter().filter(|(_, v)| v.age <= self.query_start).map(|(&k, v)| (v.age, k)).min();
            if let Some((t, old)) = tiles && ranges.is_none_or(|(age, _)| t <= age)
                && runs.is_none_or(|(age, _)| t <= age)
                && page.is_none_or(|(age, _)| t <= age) && codes.is_none_or(|(age, _)| t <= age)
            {
                self.used -= self.tiles.remove(&old).unwrap().size();
            } else if let Some((t, old)) = runs && ranges.is_none_or(|(age, _)| t <= age)
                && page.is_none_or(|(age, _)| t <= age) && codes.is_none_or(|(age, _)| t <= age)
            {
                self.used -= self.runs.remove(&old).unwrap().0.size();
            } else if let Some((t, old)) = ranges && page.is_none_or(|(age, _)| t < age) && codes.is_none_or(|(age, _)| t < age) {
                self.used -= size_of_val(&*self.ranges.remove(&old).unwrap().bounds);
            } else if let Some((t, old)) = page && codes.is_none_or(|(age, _)| t <= age) {
                self.used -= self.pages.remove(&old).unwrap().0.size();
            } else if let Some((_, old)) = codes {
                self.used -= self.codes.remove(&old).unwrap().0.size();
            } else {
                return false;
            }
        }
        self.used += bytes;
        true
    }

    // Only admit complete, physical-order zone maps. Later ordered probes
    // may touch a subset or visit partitions in a different order.
    fn remember_ranges(&mut self, col: usize, parts: &[usize], bounds: impl ExactSizeIterator<Item = (i64, i64)>) {
        if self.index.is_some() || (self.statistics.is_some() && !self.columns[col].1)
            || parts.len() < 2 || parts.len() != self.rows.len()
            || self.ranges.contains_key(&col) || !parts.iter().copied().eq(0..parts.len())
            || !self.reserve(parts.len() * size_of::<(i64, i64)>())
        {
            return;
        }
        debug_assert_eq!(bounds.len(), parts.len());
        let bounds = bounds.collect();
        self.ranges.insert(col, CachedRanges { bounds, age: self.tick });
    }

    fn column_ranges(&mut self, col: usize) -> Option<&[(i64, i64)]> {
        if let Some(index) = &self.index { return Some(&index.ranges[col]); }
        if let Some(stats) = &self.statistics && !self.columns[col].1 { return Some(&stats[col].ranges); }
        let entry = self.ranges.get_mut(&col)?;
        entry.age = self.tick;
        Some(&entry.bounds)
    }

    fn fetch(&mut self, batches: &mut [Batch], fields: &[usize], parts: &[usize]) -> Result<()> {
        self.fetch_view(batches, fields, parts, false)
    }

    fn fetch_view(&mut self, batches: &mut [Batch], fields: &[usize], parts: &[usize], offsets_only: bool) -> Result<()> {
        self.fetch_inputs(batches, fields, parts, offsets_only, None)
    }

    fn cached_page(
        &mut self, key: (usize, usize), offsets_only: bool, window: Option<&std::ops::Range<usize>>,
    ) -> Option<Arc<Page>> {
        let (page, age) = self.pages.get_mut(&key)?;
        if (!offsets_only && page.text.as_ref().is_some_and(|d| d.bytes.is_none()))
            || page.window.as_ref().is_some_and(|old| {
                window.is_none_or(|w| w.start < old.start || w.end > old.end)
            })
        {
            self.used -= self.pages.remove(&key).unwrap().0.size();
            return None;
        }
        *age = self.tick;
        Some(page.clone())
    }

    fn fetch_inputs(
        &mut self, batches: &mut [Batch], fields: &[usize], parts: &[usize], offsets_only: bool,
        selected: Option<&[Option<Vec<u32>>]>,
    ) -> Result<()> {
        self.tick = self.tick.wrapping_add(1);
        let mut missing = Vec::new();
        for &part in parts {
            for &col in fields {
                if batches[part].pages[col].is_some() { continue; }
                let key = (part, col);
                let window = selected.and_then(|s| {
                    let index = self.index.as_ref()?;
                    if self.columns[col].1 { return None; }
                    if index.columns[col] & index::BLOCKS == 0 {
                        let (lo, hi) = index.ranges[col][part];
                        if self.rows[part] < 131_072 || (lo >= 0 && hi <= 255) { return None; }
                    }
                    let rows = s[part].as_deref()?;
                    // Filtering retains source order. A later predicate
                    // can only reduce the range, never widen it.
                    debug_assert!(rows.is_sorted());
                    let span = *rows.first()? as usize..*rows.last()? as usize + 1;
                    (span.len() * 2 <= self.rows[part]).then_some(span)
                });
                if let Some(page) = self.cached_page(key, offsets_only, window.as_ref()) {
                    batches[part].pages[col] = Some(page);
                } else {
                    missing.push((key, window));
                }
            }
        }
        let file;
        let compact = if offsets_only && !missing.is_empty() && let &[c] = fields && self.columns[c].1
            && self.index.as_ref().is_some_and(|i| i.columns[c] & index::DELTAS != 0)
        {
            use crate::fs::{FileSystem, RealFs};
            let path = self.root.join("scan").join(format!("{c}.offsets"));
            file = RealFs::scan().map(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Some(offsets::parts(file.bytes(), c, &self.rows).map_err(|e| format!("{}: {e}", path.display()))?)
        } else { None };
        // A fixed worker stride can give all the large text payloads to
        // one worker. Pull pages as readers finish but admit in plan order.
        use std::sync::atomic::{AtomicUsize, Ordering};
        for wave in missing.chunks(8 * pool::query_threads(0)) {
            let next = AtomicUsize::new(0);
            let mut pages = pool::collect_parallel(wave.len(), |_| {
                let i = next.fetch_add(1, Ordering::Relaxed);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if !self.constrained && (compact.is_some() || (self.index.is_none() && !offsets_only))
                    && let Some(((part, col), None)) = wave.get(i + pool::query_threads(0).min(8))
                    && self.rows[*part] >= 131_072
                {
                    let path = self.root.join(part.to_string()).join(col.to_string());
                    crate::fs::RealFs::advise_file(&path);
                    if self.columns[*col].1 && !offsets_only {
                        crate::fs::RealFs::advise_file(&path.with_extension("off"));
                        crate::fs::RealFs::advise_file(&path.with_extension("str"));
                    }
                }
                let ((p, c), ref window) = wave[i];
                let path = self.root.join(p.to_string()).join(c.to_string());
                if let Some(frames) = &compact {
                    return (i, offsets::page(&path, self.rows[p], frames[p]));
                }
                if let Some(range) = window {
                    let bounds = self.index.as_ref().unwrap().ranges[c][p];
                    return (i, Page::window(&path, self.rows[p], range.clone(), bounds));
                }
                // A newly opened ordinary archive has no index attesting
                // that all dictionary bytes and UTF-8 boundaries are valid.
                // Validate before dropping those bytes on a length scan.
                let checked = self.index.is_some() || self.validated_text[c];
                let mut page = Page::load(&path, self.rows[p], self.columns[c].1, offsets_only && checked);
                if offsets_only && let Ok(Page { text: Some(dict), .. }) = &mut page {
                    dict.bytes = None;
                }
                (i, page)
            });
            pages.sort_unstable_by_key(|v| v.0);
            for (i, page) in pages {
                let key = wave[i].0;
                let page = Arc::new(page?);
                let bytes = page.size();
                batches[key.0].pages[key.1] = Some(page.clone());
                if self.reserve(bytes) {
                    self.pages.insert(key, (page, self.tick));
                }
            }
        }
        // Complete numeric pages compute exact bounds during decoding.
        // They can outlive the payloads, even with a small input cache.
        if self.index.is_none() && parts.len() == batches.len() {
            for &c in fields {
                if !self.columns[c].1 {
                    self.remember_ranges(c, parts, batches.iter().map(|b| b.page(c).bounds.unwrap()));
                } else if self.capacity > 0 && parts.iter().copied().eq(0..parts.len()) {
                    self.validated_text[c] = true;
                }
            }
        }
        Ok(())
    }
}

struct Batch {
    len: usize,
    pages: Vec<Option<Arc<Page>>>,
    codes: Vec<Option<Arc<codes::Codes>>>,
}

impl Batch {
    fn page(&self, col: usize) -> &Page {
        self.pages[col].as_deref().expect("bound input was projected")
    }
}
