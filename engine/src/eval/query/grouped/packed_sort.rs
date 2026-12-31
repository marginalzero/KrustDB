//! Sort by a compact lexicographic key before reducing wide, nearly
//! unique groups. The full key is retained. Row number breaks ties so
//! reductions see the same order as in the source table.
use super::{AggBuf, BLOCK, Column, DirectKey, GroupAgg, Value, active_ids, pool};

struct Part<'a> {
    key: DirectKey<'a>,
    ranks: Option<Vec<u32>>,
    width: u32,
}

fn key_parts(columns: &[(String, Column)], len: usize) -> Option<(Vec<Part<'_>>, u32)> {
    let mut fields = Vec::with_capacity(columns.len());
    let mut bits = 0;
    for (_, column) in columns {
        let key = DirectKey::try_from(column)?;
        let (ranks, size) = if matches!(key, DirectKey::Sym(..) | DirectKey::Enum(..)) {
            // Symbol IDs are assigned in encounter order. Rank the observed
            // spellings once before packing them into an ordered integer.
            let mut seen = vec![0; key.domain().div_ceil(64)];
            let mut ids = [0; BLOCK];
            for start in (0..len).step_by(BLOCK) {
                key.fill_block(start, &mut ids[..BLOCK.min(len - start)], &mut seen);
            }
            let active: Vec<_> = active_ids(&seen).into_iter().map(|v| v as u32).collect();
            (Some(key.sym_rank_table(&active)?), active.len())
        } else {
            (None, key.domain())
        };
        let width = usize::BITS - (size - 1).leading_zeros();
        bits += width;
        if bits > 64 { return None; }
        fields.push(Part { key, ranks, width });
    }
    Some((fields, bits))
}

fn encode(parts: &[Part<'_>], start: usize, keys: &mut [u64]) {
    keys.fill(0);
    let mut buf = [0u32; BLOCK];
    for part in parts {
        if part.width == 0 { continue; }
        let ids = &mut buf[..keys.len()];
        part.key.fill_ids_only(start, ids);
        if let Some(ranks) = &part.ranks {
            for id in &mut *ids { *id = ranks[*id as usize]; }
        }
        for (v, &id) in keys.iter_mut().zip(ids.iter()) {
            *v = (*v << part.width) | u64::from(id);
        }
    }
}

pub(super) fn aggregate(
    by: &[(String, Column)], aggs: &[GroupAgg<'_>], rows: Option<&[usize]>, len: usize, threads: usize,
) -> Option<(Vec<usize>, Vec<Column>)> {
    if !(3..=8).contains(&by.len()) || len < 65_536 || len > u32::MAX as usize
        || aggs.iter().any(|a| !matches!(a, GroupAgg::Count | GroupAgg::SumFloat(_)
            | GroupAgg::SumLong(_) | GroupAgg::SumInt(_) | GroupAgg::AvgFloat(_) | GroupAgg::AvgLong(_)))
    {
        return None;
    }
    let per_row = aggs.iter().fold(56usize, |n, a| n.saturating_add(AggBuf::slot_bytes(a)));
    if !crate::memory::fits_scratch(len.saturating_mul(per_row)) { return None; }
    let (parts, bits) = key_parts(by, len)?;
    if bits < len.ilog2() { return None; }
    let mut sample = [0; BLOCK];
    encode(&parts, 0, &mut sample);
    sample.sort_unstable();
    if sample.windows(2).filter(|w| w[0] == w[1]).count() > BLOCK / 4 { return None; }

    let slots = len.div_ceil(4096).clamp(16, 512).next_power_of_two();
    let shift = bits - slots.ilog2();
    let buckets = pool::map_chunks(len, BLOCK, 32_768, threads, |range| {
        let mut keys = [0; BLOCK];
        let cap = range.len().div_ceil(slots);
        let mut buckets: Vec<Vec<(u64, u32)>> = (0..slots).map(|_| Vec::with_capacity(cap)).collect();
        for start in (range.start..range.end).step_by(BLOCK) {
            let n = (range.end - start).min(BLOCK);
            encode(&parts, start, &mut keys[..n]);
            for (j, &key) in keys[..n].iter().enumerate() {
                buckets[(key >> shift) as usize].push((key, (start + j) as u32));
            }
        }
        buckets
    });
    let reduce = |slot: usize| {
        let mut entries = Vec::with_capacity(buckets.iter().map(|shard| shard[slot].len()).sum());
        for shard in &buckets { entries.extend_from_slice(&shard[slot]); }
        entries.sort_unstable();
        let mut reps = Vec::with_capacity(entries.len());
        let mut states: Vec<_> = aggs.iter().map(|a| AggBuf::new_sized(a, 0)).collect();
        let mut gids = [0; BLOCK];
        let mut positions = [0; BLOCK];
        let mut last = None;
        for chunk in entries.chunks(BLOCK) {
            for (j, &(key, row)) in chunk.iter().enumerate() {
                let i = row as usize;
                if last != Some(key) {
                    reps.push(i);
                    last = Some(key);
                }
                gids[j] = (reps.len() - 1) as u32;
                positions[j] = rows.map_or(i, |indices| indices[i]);
            }
            for (state, agg) in states.iter_mut().zip(aggs) {
                state.ensure_len(reps.len());
                state.update_block_indexed(agg, &gids[..chunk.len()], &positions[..chunk.len()]);
            }
        }
        let order: Vec<_> = (0..reps.len()).collect();
        let cols: Vec<_> = states.into_iter().zip(aggs).map(|(state, agg)| state.finish(agg, &order)).collect();
        (reps, cols)
    };
    let results = if threads == 1 { (0..slots).map(reduce).collect() } else { pool::collect_parallel(slots, reduce) };
    let mut reps = Vec::with_capacity(len);
    let mut columns = vec![Vec::new(); aggs.len()];
    for (part, cols) in results {
        if part.is_empty() { continue; }
        reps.extend(part);
        for (chunks, col) in columns.iter_mut().zip(cols) { chunks.push(Value::Vector(col)); }
    }
    let result = columns.into_iter().map(|mut chunks| {
        if chunks.len() == 1 { return Column::of_list(chunks.pop()?); }
        Column::concat_chunks(&chunks).ok().flatten()
    }).collect::<Option<Vec<_>>>()?;
    Some((reps, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sym;
    use std::collections::BTreeMap;

    #[test]
    fn packed_order_matches_a_six_field_map_with_duplicates_and_nulls() {
        let n = 140_000usize;
        let alphabet: Vec<_> = ["packed-z", "packed-a", "packed-x", ""].map(Sym::new).into();
        let mut syms = [Vec::new(), Vec::new(), Vec::new()];
        let mut ints = [Vec::new(), Vec::new(), Vec::new()];
        let mut groups = BTreeMap::new();
        let mut source = vec![0.; 2 * n];
        let rows: Vec<_> = (0..n).map(|i| 2 * i + 1).collect();
        for (i, &row) in rows.iter().enumerate() {
            let j = i % 70_000;
            let key = (alphabet[j % 4], alphabet[(j / 11) % 3], alphabet[(j / 23) % 4],
                if j % 31 == 0 { i32::MIN } else { (j % 71) as i32 - 20 },
                (j % 97) as i32, (j % 10_007) as i32);
            syms[0].push(key.0);
            syms[1].push(key.1);
            syms[2].push(key.2);
            ints[0].push(key.3);
            ints[1].push(key.4);
            ints[2].push(key.5);
            source[row] = if i % 113 == 0 { f64::NAN } else { (i % 47) as f64 };
            let entry = groups.entry(key).or_insert((i, 0i64, 0.0));
            entry.1 += 1;
            if !source[row].is_nan() { entry.2 += source[row]; }
        }
        let fields: Vec<_> = syms.into_iter().map(|v| Column::Symbols(v.into()))
            .chain(ints.into_iter().map(|v| Column::Ints(v.into())))
            .enumerate().map(|(i, v)| (format!("key{i}"), v)).collect();
        let measures = [GroupAgg::Count, GroupAgg::SumFloat(&source)];
        for threads in [1, 4] {
            let (reps, results) = aggregate(&fields, &measures, Some(&rows), n, threads).unwrap();
            let [Column::Longs(counts), Column::Floats(sums)] = results.as_slice() else { panic!() };
            assert_eq!(reps.len(), groups.len());
            for (idx, &(rep, count, sum)) in groups.values().enumerate() {
                assert_eq!((reps[idx], counts[idx], sums[idx]), (rep, count, sum));
            }
        }
    }
}
