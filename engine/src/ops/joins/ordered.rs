//! Monotone and per-symbol cursors for typed as-of joins.
use crate::Sym;

// When both clocks are ordered, a forward scan can replace a predecessor
// search per left row. Check the entire order before changing algorithms,
// preserving the ordinary search semantics on unsorted input.
pub(super) fn merge<T: Ord + Sync>(
    left: &[T], right: &[T], keys: Option<(&[Sym], &[Sym])>, threads: usize,
) -> Option<Vec<Option<usize>>> {
    let n = left.len();
    if n < 8192 || right.len() > n.saturating_mul(4) { return None; }
    let workers = threads.min(n / 8192).max(1);
    let domain = if keys.is_some() {
        // A symbol cursor needs carry-in from earlier right rows. Bound
        // the total prefix work and the size of the private tables.
        let domain = Sym::max_id();
        if right.len().saturating_mul(workers) > n.saturating_mul(2) || domain > 65_536
            || !crate::memory::fits_scratch(domain * workers * size_of::<usize>())
        {
            return None;
        }
        domain
    } else { 0 };
    if !left.is_sorted() || !right.is_sorted() { return None; }
    let mut matches = vec![None; n];
    crate::pool::for_each_chunk_mut(&mut matches, workers, |start, dst| {
        let times = &left[start..start + dst.len()];
        if let Some((ls, rs)) = keys {
            let mut last = vec![0usize; domain];
            let mut pos = 0;
            for (i, (t, hit)) in times.iter().zip(dst.iter_mut()).enumerate() {
                // Consume the complete right tie. A zero cursor denotes
                // no match, even if the first table row is a valid hit.
                while pos < right.len() && right[pos] <= *t {
                    last[rs[pos].raw_id() as usize] = pos + 1;
                    pos += 1;
                }
                *hit = last[ls[start + i].raw_id() as usize].checked_sub(1);
            }
        } else {
            let mut pos = right.partition_point(|x| x <= &times[0]);
            for (t, hit) in times.iter().zip(dst.iter_mut()) {
                while pos < right.len() && right[pos] <= *t { pos += 1; }
                *hit = pos.checked_sub(1);
            }
        }
    });
    Some(matches)
}

// Only the time column owns this small derived index. Recheck the
// symbol boundaries on every query, including after either input changes.
struct TimeBreaks(Option<Vec<usize>>);

pub(super) fn parted<T: Copy + Ord + Sync>(
    left: &[T], right: &crate::Items<T>, ls: &[Sym], rs: &[Sym], groups: &[std::ops::Range<usize>], threads: usize,
) -> Option<Vec<Option<usize>>> {
    let n = left.len();
    if n < 8192 || right.len() > n.saturating_mul(128) || right.is_mapped()
        || crate::memory::index_budget() != 0
        || !ls[..32].iter().all(|s| *s == ls[0])
    {
        return None;
    }
    let breaks = right.cached(|| {
        let mut cuts = Vec::new();
        for (i, pair) in right.windows(2).enumerate() {
            if pair[1] < pair[0] {
                if cuts.len() == 1024 { return TimeBreaks(None); }
                cuts.push(i + 1);
            }
        }
        TimeBreaks(Some(cuts))
    });
    if breaks.0.as_ref()?.iter().any(|&i| rs[i] == rs[i - 1]) { return None; }

    let times = &right[..];
    let workers = threads.min(n / 8192).max(1);
    let mut matches = vec![None; n];
    crate::pool::for_each_chunk_mut(&mut matches, workers, |start, dst| {
        let mut run = 0..0;
        let mut pos = 0;
        for (i, hit) in dst.iter_mut().enumerate() {
            let row = start + i;
            let t = left[row];
            if i == 0 || ls[row] != ls[row - 1] || t < left[row - 1] {
                run = groups.get(ls[row].raw_id() as usize).cloned().unwrap_or(0..0);
                pos = run.start + times[run.clone()].partition_point(|x| *x <= t);
            } else if t != left[row - 1] && pos < run.end && times[pos] <= t {
                // Gallop over long stretches of quotes between two trades,
                // then find the last tie inside the remaining interval.
                let mut step = 1;
                while step < run.end - pos && times[pos + step] <= t {
                    pos += step;
                    step *= 2;
                }
                let limit = (pos + step).min(run.end);
                pos += 1;
                pos += times[pos..limit].partition_point(|x| *x <= t);
            }
            *hit = if pos > run.start { Some(pos - 1) } else { None };
        }
    });
    Some(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_probes_keep_ties_and_missing_symbols_at_worker_boundaries() {
        let mut left: Vec<i32> = (0..32_785).map(|i| i / 3 - 5).collect();
        let right: Vec<i32> = (0..8192).map(|i| i / 3 * 4).collect();
        let a = Sym::new("a");
        let b = Sym::new("b");
        let missing = Sym::new("missing");
        let ls: Vec<_> = (0..left.len()).map(|i| [a, b, missing][i % 3]).collect();
        let rs: Vec<_> = (0..right.len()).map(|i| [b, a][i % 2]).collect();
        let positions = |symbol| rs.iter().enumerate().filter_map(|(i, &s)| (s == symbol).then_some(i)).collect::<Vec<_>>();
        let groups = [positions(a), positions(b), Vec::new()];
        for threads in [1, 4] {
            let hits = merge(&left, &right, None, threads).unwrap();
            for (&t, hit) in left.iter().zip(hits) {
                assert_eq!(hit, right.partition_point(|&r| r <= t).checked_sub(1));
            }
            if Sym::max_id() <= 65_536 && let Some(hits) = merge(&left, &right, Some((&ls, &rs)), threads) {
                for (i, hit) in hits.into_iter().enumerate() {
                    let ix = &groups[i % 3];
                    let end = ix.partition_point(|&j| right[j] <= left[i]);
                    assert_eq!(hit, ix[..end].last().copied());
                }
            }
        }
        assert!(merge(&left, &[2, 3, 1], None, 4).is_none());
        left[30_000] = i32::MIN;
        assert!(merge(&left, &right, None, 4).is_none());
    }

    #[test]
    fn parted_search_checks_runs_again_and_restarts_for_earlier_probes() {
        let (a, b, other) = (Sym::new("d1"), Sym::new("d2"), Sym::new("other"));
        let mut groups = vec![0..0; Sym::max_id()];
        groups[a.raw_id() as usize] = 0..16_384;
        groups[b.raw_id() as usize] = 16_384..32_768;
        let mut right: crate::Items<i64> = (0..32_768).map(|i| i % 16_384 / 3).collect();
        let rs: Vec<_> = (0..right.len()).map(|i| if i < 16_384 { a } else { b }).collect();
        let ls: Vec<_> = (0..32_801).map(|i| [a, b, other][i / 5000 % 3]).collect();
        let left: Vec<i64> = (0..32_801).map(|i| i / 4 * 17 % 7000 - 10).collect();
        for threads in [1, 4] {
            let hits = parted(&left, &right, &ls, &rs, &groups, threads).unwrap();
            for (i, hit) in hits.into_iter().enumerate() {
                let run = &groups[ls[i].raw_id() as usize];
                let end = right[run.clone()].partition_point(|&t| t <= left[i]);
                assert_eq!(hit, end.checked_sub(1).map(|j| run.start + j));
            }
        }
        let changed = vec![a; right.len()];
        assert!(parted(&left, &right, &ls, &changed, &groups, 4).is_none());
        right.make_mut()[8192] = -1;
        assert!(parted(&left, &right, &ls, &rs, &groups, 4).is_none());
    }
}
