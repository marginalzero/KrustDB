//! Right ordinals shared by equijoins, as-of joins and window joins.
use super::{index_all_positions, lookup_all};
use crate::{
    Column, Domain, QError, Sym,
    fast_hash::FastBuildHasher,
    items::Attr,
    ops::limit,
};
use std::collections::{HashMap, hash_map::Entry};
use std::hash::{BuildHasher, Hash};
use std::ops::Range;
use std::sync::Arc;

/// Right-table coordinates of a key, in encounter order.
#[derive(Clone, Copy, Debug)]
pub(super) enum Positions<'a> {
    Run(&'a Range<usize>),
    Selected(&'a [usize]),
}

impl Positions<'_> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Run(run) => run.len(),
            Self::Selected(rows) => rows.len(),
        }
    }

    pub(super) fn source_row(self, i: usize) -> usize {
        debug_assert!(i < self.len());
        match self {
            Self::Run(run) => run.start + i,
            Self::Selected(rows) => rows[i],
        }
    }

    pub(super) fn iter(self) -> impl ExactSizeIterator<Item = usize> {
        (0..self.len()).map(move |i| self.source_row(i))
    }
}

const PARTED_SYM_DIRECT_LIMIT: usize = 262_144;

/// Match only compatible columns, as checked by the calling join.
/// Positions preserve source row order, including disjoint runs and ties.
pub(super) enum TemporalGroups<'a> {
    Long(&'a [i64], ExactPositions<i64>),
    Int(&'a [i32], ExactPositions<i32>),
    Short(&'a [i16], ExactPositions<i16>),
    Byte(&'a [u8], ExactPositions<u8>),
    Bool(&'a [bool], ExactPositions<bool>),
    SymbolParted(SymbolKeys<'a>, Arc<Option<Vec<Range<usize>>>>),
    Symbol(SymbolKeys<'a>, ExactPositions<usize>),
    Rows {
        left: &'a [&'a Column],
        right: &'a [&'a Column],
        index: HashMap<u64, Vec<Vec<usize>>>,
    },
}

impl<'a> TemporalGroups<'a> {
    pub(super) fn build(
        left: &'a [&'a Column],
        right: &'a [&'a Column],
        right_len: usize,
    ) -> Result<Self, QError> {
        // Match resolved symbols because domains may reorder or repeat names.
        if let ([l_col], [r_col]) = (left, right)
            && let Some(l) = SymbolKeys::new(l_col)
            && let Some(r) = SymbolKeys::new(r_col)
        {
            // Fast O(1) cached direct-indexed run table for `p#sym` right columns.
            if let Column::Symbols(r_syms) = *r_col
                && r_syms.attr() == Attr::Parted
                && l.len() > SMALL_PROBES
                && Sym::max_id() <= PARTED_SYM_DIRECT_LIMIT
                && crate::memory::fits_scratch(
                    Sym::max_id().saturating_mul(size_of::<Range<usize>>()),
                )
            {
                let cached = r_col.cached(|| -> Option<Vec<Range<usize>>> {
                    let mut runs = vec![0..0usize; Sym::max_id()];
                    let mut i = 0usize;
                    while i < r_syms.len() {
                        let id = r_syms[i].raw_id() as usize;
                        let start = i;
                        i += 1;
                        while i < r_syms.len() && r_syms[i].raw_id() as usize == id {
                            i += 1;
                        }
                        if id >= runs.len() {
                            runs.resize(id + 1, 0..0);
                        }
                        if !runs[id].is_empty() {
                            return None;
                        }
                        runs[id] = start..i;
                    }
                    Some(runs)
                });
                if cached.is_some() {
                    return Ok(Self::SymbolParted(l, cached));
                }
            }
            let index = r.positions(&l)?;
            return Ok(Self::Symbol(l, index));
        }
        Ok(match (left, right) {
            ([Column::Longs(l)], [Column::Longs(r)])
            | ([Column::Timestamps(l)], [Column::Timestamps(r)])
            | ([Column::Timespans(l)], [Column::Timespans(r)]) => {
                Self::Long(l, ExactPositions::build(l, r, Default::default())?)
            }
            ([Column::Ints(l)], [Column::Ints(r)])
            | ([Column::Months(l)], [Column::Months(r)])
            | ([Column::Dates(l)], [Column::Dates(r)])
            | ([Column::Minutes(l)], [Column::Minutes(r)])
            | ([Column::Seconds(l)], [Column::Seconds(r)])
            | ([Column::Times(l)], [Column::Times(r)]) => {
                Self::Int(l, ExactPositions::build(l, r, Default::default())?)
            }
            ([Column::Shorts(l)], [Column::Shorts(r)]) => {
                Self::Short(l, ExactPositions::build(l, r, Default::default())?)
            }
            ([Column::Bytes(l)], [Column::Bytes(r)]) | ([Column::Chars(l)], [Column::Chars(r)]) => {
                Self::Byte(l, ExactPositions::build(l, r, Default::default())?)
            }
            ([Column::Bools(l)], [Column::Bools(r)]) => {
                Self::Bool(l, ExactPositions::build(l, r, Default::default())?)
            }
            _ => Self::Rows { left, right, index: index_all_positions(right, right_len) },
        })
    }

    #[inline]
    pub(super) fn get(&self, row: usize) -> Positions<'_> {
        match self {
            Self::Long(left, index) => index.get(left[row]),
            Self::Int(left, index) => index.get(left[row]),
            Self::Short(left, index) => index.get(left[row]),
            Self::Byte(left, index) => index.get(left[row]),
            Self::Bool(left, index) => index.get(left[row]),
            Self::SymbolParted(left, runs) => {
                static EMPTY: Range<usize> = 0..0;
                let id = left.get(row).raw_id() as usize;
                let run = runs
                    .as_ref()
                    .as_deref()
                    .and_then(|v| v.get(id))
                    .unwrap_or(&EMPTY);
                Positions::Run(run)
            }
            Self::Symbol(left, index) => index.get(left.get(row).id()),
            Self::Rows { left, right, index } => {
                Positions::Selected(lookup_all(index, left, row, right))
            }
        }
    }
}

pub(super) enum SymbolKeys<'a> {
    Plain(&'a [Sym]),
    Enum(&'a Domain, &'a [i32]),
}

impl<'a> SymbolKeys<'a> {
    fn new(column: &'a Column) -> Option<Self> {
        match column {
            Column::Symbols(v) => Some(Self::Plain(v)),
            Column::Enums(d, v) if !d.uses_ordinals() => Some(Self::Enum(d, v)),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Plain(symbols) => symbols.len(),
            Self::Enum(_, indices) => indices.len(),
        }
    }

    fn positions(self, left: &Self) -> Result<ExactPositions<usize>, QError> {
        /*
         * Each interned spelling has one process-local ID. Resolve both
         * domains before using those IDs as keys in this transient index.
         */
        let count = match left {
            Self::Plain(symbols) => symbols.len(),
            Self::Enum(_, indices) => indices.len(),
        };
        let mut ids = [0; SMALL_PROBES];
        let probes = ids.get_mut(..count).map(|ids| {
            for (i, id) in ids.iter_mut().enumerate() {
                *id = left.get(i).id();
            }
            &*ids
        });
        match self {
            Self::Plain(v) => ExactPositions::mapped(probes, v, Default::default(), Sym::id),
            Self::Enum(d, v) => {
                ExactPositions::mapped(probes, v, Default::default(), |i| d.resolve(i).id())
            }
        }
    }

    fn get(&self, row: usize) -> Sym {
        match self {
            Self::Plain(symbols) => symbols[row],
            Self::Enum(domain, indices) => domain.resolve(indices[row]),
        }
    }
}

enum Posting {
    Run(Range<usize>),
    Aliases(Range<usize>),
    Many(Vec<usize>),
}

impl Posting {
    fn extend(rows: &mut Vec<usize>, run: Range<usize>) -> Result<(), QError> {
        rows.try_reserve(run.len()).map_err(|_| limit())?;
        rows.extend(run);
        Ok(())
    }

    #[inline]
    fn append<T: Eq>(&mut self, right: &[T], run: Range<usize>) -> Result<(), QError> {
        // Interleaved quotes usually add one row to an existing vector.
        if let Self::Many(rows) = self
            && run.len() == 1
        {
            rows.try_reserve(1).map_err(|_| limit())?;
            rows.push(run.start);
            return Ok(());
        }
        self.append_run(right, run)
    }

    fn append_run<T: Eq>(&mut self, right: &[T], run: Range<usize>) -> Result<(), QError> {
        let mut rows = Vec::new();
        match self {
            Self::Many(rows) => return Self::extend(rows, run),
            Self::Run(first) | Self::Aliases(first) if first.end == run.start => {
                *self = Self::Aliases(first.start..run.end);
                return Ok(());
            }
            Self::Run(first) if first.len() == 1 => {
                rows.try_reserve(1 + run.len()).map_err(|_| limit())?;
                rows.push(first.start);
            }
            Self::Run(first) => Self::extend(&mut rows, first.clone())?,
            Self::Aliases(first) => {
                /*
                 * Adjacent raw indices may name the same symbol. Only after a
                 * gap, replay their original reservations. Growing from their
                 * combined length can nearly double the final capacity.
                 */
                let mut end = first.start;
                for chunk in right[first.clone()].chunk_by(|a, b| a == b) {
                    end += chunk.len();
                    // A singleton shares its first allocation with the next run.
                    if end > first.start + 1 {
                        let start = first.start + rows.len();
                        Self::extend(&mut rows, start..end)?;
                    }
                }
            }
        }
        Self::extend(&mut rows, run)?;
        *self = Self::Many(rows);
        Ok(())
    }
}

const SMALL_PROBES: usize = 8;

/// Bound the number of equality checks per right run. Larger left
/// inputs use the full index regardless of how many probes are distinct.
fn small_probes<K>(left: &[K]) -> Option<&[K]> {
    (left.len() <= SMALL_PROBES).then_some(left)
}

pub(super) struct ExactPositions<K, S = FastBuildHasher> {
    keys: HashMap<K, Posting, S>,
}

impl<K: Eq + Hash + Copy, S: BuildHasher> ExactPositions<K, S> {
    pub(super) fn build(left: &[K], right: &[K], hasher: S) -> Result<Self, QError> {
        Self::mapped(small_probes(left), right, hasher, |k| k)
    }

    fn mapped<T: Copy + Eq>(
        probes: Option<&[K]>,
        right: &[T],
        hasher: S,
        key: impl Fn(T) -> K,
    ) -> Result<Self, QError> {
        /*
         * Keep consecutive positions inline and hash equal runs once.
         * Each range lies within the same input slice and ranges arrive
         * in right-row order even when a key has several disjoint runs.
         */
        let mut start = 0;
        let runs = right.chunk_by(|a, b| a == b).map(|run| {
            let range = start..start + run.len();
            start = range.end;
            (key(run[0]), range)
        });
        if let Some(probes) = probes {
            return Self::restricted(probes, right, runs, hasher);
        }
        let mut keys = HashMap::with_capacity_and_hasher(right.len().min(16), hasher);
        for (k, run) in runs {
            match keys.entry(k) {
                Entry::Vacant(slot) => {
                    slot.insert(Posting::Run(run));
                }
                Entry::Occupied(mut slot) => slot.get_mut().append(right, run)?,
            }
        }
        Ok(Self { keys })
    }

    fn restricted<T: Eq>(
        probes: &[K],
        right: &[T],
        runs: impl Iterator<Item = (K, Range<usize>)>,
        hasher: S,
    ) -> Result<Self, QError> {
        let mut keys = HashMap::with_hasher(hasher);
        if probes.is_empty() {
            return Ok(Self { keys });
        }
        // Duplicate probes share the first slot. Hash only the keys that matched.
        let mut hits: [Option<Posting>; SMALL_PROBES] = [const { None }; SMALL_PROBES];
        for (k, run) in runs {
            if let Some(i) = probes.iter().position(|&p| p == k) {
                match &mut hits[i] {
                    Some(posting) => posting.append(right, run)?,
                    slot => *slot = Some(Posting::Run(run)),
                }
            }
        }
        for (&probe, hit) in probes.iter().zip(hits) {
            if let Some(hit) = hit {
                keys.insert(probe, hit);
            }
        }
        Ok(Self { keys })
    }

    pub(super) fn get(&self, key: K) -> Positions<'_> {
        match self.keys.get(&key) {
            None => Positions::Selected(&[]),
            Some(Posting::Run(run) | Posting::Aliases(run)) => Positions::Run(run),
            Some(Posting::Many(rows)) => Positions::Selected(rows),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{BuildHasherDefault, Hasher, RandomState};

    #[derive(Default)]
    struct Collision;
    impl Hasher for Collision {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, _: &[u8]) {}
    }

    #[test]
    fn enum_groups_compare_resolved_values_across_domains_and_missing_indices() {
        use crate::Value;
        use std::sync::Arc;

        fn resolved(c: &Column, i: usize) -> Value {
            match c {
                Column::Symbols(v) => Value::Symbol(v[i]),
                Column::Enums(domain, v) => domain.resolve_value(v[i]),
                _ => unreachable!(),
            }
        }

        let atoms = [Sym::new("A"), Sym::new(""), Sym::from_bytes(b"\xff"), Sym::new("A")];
        let ords = [0, 3, 3, 1, i32::MIN, 2, 0, -1, 0, 99, 2, i32::MAX];
        let make = |d| Column::Enums(Arc::new(d), ords.to_vec().into());
        let keys = [
            make(Domain::symbols(Sym::new("a"), atoms.to_vec())),
            make(Domain::symbols(Sym::new("b"), vec![atoms[2], atoms[0]])),
            make(Domain::ordinals(Sym::new("missing"))),
            Column::Enums(
                Arc::new(Domain::symbols(Sym::new("small"), vec![atoms[2], atoms[0]])),
                vec![0, 0, i32::MIN, 99, 1].into(),
            ),
            Column::Symbols(atoms.to_vec().into()),
        ];
        for l in &keys {
            for r in &keys {
                let (left, right) = ([l], [r]);
                let groups = TemporalGroups::build(&left, &right, r.len()).unwrap();
                for i in 0..l.len() {
                    let expected: Vec<_> = (0..r.len())
                        .filter(|&j| resolved(l, i) == resolved(r, j))
                        .collect();
                    assert_eq!(groups.get(i).iter().collect::<Vec<_>>(), expected);
                }
            }
        }
    }

    #[test]
    fn temporal_symbol_keys_preserve_raw_bytes_across_the_probe_threshold() {
        let names: [&[u8]; 9] = [
            b"", b"\xff", b"\xfe", b"X", b"XX", b"X\0", b"\xef\xbf\xbd", b"Y", b"X",
        ];
        let symbols = names.map(Sym::from_bytes);
        let mut rng = fastrand::Rng::with_seed(789);
        let rows: Vec<i32> = (0..511).map(|_| rng.i32(-1..11)).collect();
        let right = Column::Enums(
            std::sync::Arc::new(Domain::symbols(Sym::new("quotes"), symbols.to_vec())),
            rows.clone().into(),
        );
        for n in [0, 1, SMALL_PROBES, SMALL_PROBES + 1, 41] {
            let left = Column::Symbols(symbols.iter().rev().copied().cycle().take(n).collect());
            let (l, r) = ([&left], [&right]);
            let index = TemporalGroups::build(&l, &r, rows.len()).unwrap();
            for (i, &probe) in names.iter().rev().cycle().take(n).enumerate() {
                let expected: Vec<_> = (0..rows.len())
                    .filter(|&j| names.get(rows[j] as usize).copied().unwrap_or(b"") == probe)
                    .collect();
                assert_eq!(index.get(i).iter().collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn collisions_preserve_exact_keys_and_right_order() {
        let same =
            ExactPositions::build(&[i64::MIN], &[i64::MIN; 1025], RandomState::new()).unwrap();
        assert!(matches!(same.keys[&i64::MIN], Posting::Run(_)));
        assert_eq!(
            same.get(i64::MIN).iter().collect::<Vec<_>>(),
            (0..1025).collect::<Vec<_>>()
        );
        for n in [0, 1, 2, 17, 2047, 2048, 2049, 10001] {
            let mut rows: Vec<_> = (0..n).map(|i| (i * 13) % 17).collect();
            if n > 2 {
                rows[0] = i64::MIN;
                rows[1] = i64::MAX;
                rows[2] = i64::MIN;
            }
            let index =
                ExactPositions::build(&rows, &rows, BuildHasherDefault::<Collision>::default())
                    .unwrap();
            let mut packed = 0;
            for k in (-1..=17).chain([i64::MAX, i64::MIN]) {
                let expected: Vec<_> = (0..rows.len()).filter(|&i| rows[i] == k).collect();
                assert_eq!(index.get(k).iter().collect::<Vec<_>>(), expected);
                if expected.len() > 1 {
                    packed += expected.len();
                }
            }
            let repeated: usize = index
                .keys
                .values()
                .map(|p| match p {
                    Posting::Run(run) if run.len() == 1 => 0,
                    Posting::Run(run) | Posting::Aliases(run) => run.len(),
                    Posting::Many(rows) => rows.len(),
                })
                .sum();
            assert_eq!(repeated, packed);
        }
    }

    #[test]
    fn small_probe_sets_retain_only_requested_exact_keys() {
        let keys = Column::Longs((0..8193).map(|i| (i / 3) % 521).collect());
        let probes = [0, 4, 520, 4, i64::MIN, 901, 3, 10, 5, 6, 8, 9];
        for n in 0..=probes.len() {
            let left = Column::Longs(probes[..n].to_vec().into());
            let (l, r) = ([&left], [&keys]);
            let groups = TemporalGroups::build(&l, &r, keys.len()).unwrap();
            let TemporalGroups::Long(_, index) = &groups else {
                panic!("expected exact keys")
            };
            if n <= SMALL_PROBES {
                assert!(index.keys.keys().all(|key| probes[..n].contains(key)));
            }
            for (i, probe) in probes[..n].iter().enumerate() {
                let expected: Vec<_> = (0..keys.len())
                    .filter(|&j| ((j / 3) % 521) as i64 == *probe)
                    .collect();
                assert_eq!(groups.get(i).iter().collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn adjacent_aliases_share_a_run_and_disjoint_keys_keep_every_row() {
        let keys = [0, 0, 1, 2, 1, 2, 3, 0, 0, 3];
        let alias = |i| if i == 2 { 1 } else { i };
        let index = ExactPositions::mapped(None, &keys, RandomState::new(), alias).unwrap();
        assert!(matches!(index.get(1), Positions::Run(run) if *run == (2..6)));
        assert_eq!(index.get(1).iter().collect::<Vec<_>>(), [2, 3, 4, 5]);
        assert_eq!(index.get(0).iter().collect::<Vec<_>>(), [0, 1, 7, 8]);
        assert_eq!(index.get(3).iter().collect::<Vec<_>>(), [6, 9]);
        assert_eq!(index.get(2).len(), 0);
    }

    #[test]
    fn a_gap_after_aliases_keeps_the_capacity_of_raw_runs() {
        let alias = |k: u8| k.min(1);
        for a in 1..=12 {
            for b in 1..=12 {
                for c in [0, 1, 3, 16, 29] {
                    let mut keys = vec![0, 0];
                    let mut expected = Vec::new();
                    let mut start = keys.len();
                    for (key, n) in [(1, a), (2, b), (1, c), (0, 2), (2, 1), (1, 7), (2, 31)] {
                        keys.extend(std::iter::repeat_n(key, n));
                        if key == 0 {
                            start = keys.len();
                        } else if keys.len() - start > 1 || !expected.is_empty() {
                            expected.reserve(keys.len() - start);
                            expected.extend(start..keys.len());
                            start = keys.len();
                        }
                    }
                    for probes in [None, Some(&[1, 1][..])] {
                        let index =
                            ExactPositions::mapped(probes, &keys, RandomState::new(), alias)
                                .unwrap();
                        let Posting::Many(rows) = &index.keys[&1] else {
                            panic!("disjoint key");
                        };
                        assert_eq!(rows, &expected);
                        assert_eq!(rows.capacity(), expected.capacity(), "{a} {b} {c}");
                    }
                }
            }
        }
    }

    #[test]
    fn interleaved_rows_reuse_the_capacity_of_each_posting() {
        let mut right = Vec::new();
        let mut expected = Vec::new();
        let mut posting = Posting::Run(0..1);
        right.push(7);
        for len in std::iter::repeat_n(1, 2048).chain([2, 7, 2048, 1, 8193, 1]) {
            right.push(9);
            let start = right.len();
            right.extend(std::iter::repeat_n(7, len));
            let run = start..right.len();
            if expected.is_empty() {
                expected.reserve(1 + len);
                expected.push(0);
            } else {
                expected.reserve(len);
            }
            expected.extend(run.clone());
            posting.append(&right, run).unwrap();
            let Posting::Many(rows) = &posting else {
                panic!("disjoint rows must retain their ordinals");
            };
            assert_eq!(rows.capacity(), expected.capacity());
            assert_eq!(rows, &expected);
        }
    }

    #[test]
    fn clustered_and_interleaved_keys_preserve_individual_ordinals() {
        let mut rows = vec![3; 8193];
        rows.extend([-1, 0, 3, 0, 1, 3, 1, 3]);
        rows.extend(std::iter::repeat_n(-1, 4097));
        rows.extend(std::iter::repeat_n(3, 4096));
        let index = ExactPositions::build(&rows, &rows, RandomState::new()).unwrap();
        for key in -1..=4 {
            let positions: Vec<_> = (0..rows.len()).filter(|&i| rows[i] == key).collect();
            assert_eq!(index.get(key).iter().collect::<Vec<_>>(), positions);
        }
    }

    #[test]
    fn narrow_temporal_keys_match_row_lookup_at_sentinel_and_run_boundaries() {
        fn compare(left: &Column, right: &Column) {
            let (probes, keys) = ([left], [right]);
            let rows = index_all_positions(&keys, right.len());
            let groups = TemporalGroups::build(&probes, &keys, right.len()).unwrap();
            for i in 0..left.len() {
                assert_eq!(
                    groups.get(i).iter().collect::<Vec<_>>(),
                    lookup_all(&rows, &probes, i, &keys)
                );
            }
        }

        let shorts = [i16::MIN, 0, i16::MIN + 1, i16::MAX, -1, 0, 1, i16::MIN];
        let bytes = [0, 32, 127, 128, 255, 0, 32, 1];
        for n in [0, 1, 2, 17, 256, 4097] {
            let keys = |i: usize| if i < n / 2 { 0 } else { i % shorts.len() };
            compare(
                &Column::Shorts([shorts.as_slice(), &[2]].concat().into()),
                &Column::Shorts((0..n).map(|i| shorts[keys(i)]).collect()),
            );
            let targets = [bytes.as_slice(), &[9]].concat();
            let input: Vec<_> = (0..n).map(|i| bytes[keys(i)]).collect();
            for make in [Column::Bytes, Column::Chars] {
                compare(&make(targets.clone().into()), &make(input.clone().into()));
            }
            compare(
                &Column::Bools(vec![true, false, true].into()),
                &Column::Bools((0..n).map(|i| keys(i) == 1).collect()),
            );
        }
    }
}
