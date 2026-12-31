//! Aggregations, running aggregates, moving windows and weighted and paired
//! statistics.
use super::{
    as_long, dict, dyad, items, length, list, matches, num, rank_err, simple, type_err, Simple,
};
use crate::{Column, error::QError, value::{Builtin, Value}};

/// Sum floats as q does: eight accumulators filled round-robin, then
/// added in order.
#[cfg(test)]
fn float_sum(values: impl Iterator<Item = f64>) -> f64 {
    let mut acc = [0.0; 8];
    for (n, v) in values.enumerate() {
        acc[n % 8] += v;
    }
    acc.iter().fold(0.0, |s, a| s + a)
}

/// Sums over the same accepted rows share the lane counter. A paired
/// reduction advances once for every valid input pair, even when a
/// derived term (such as infinity times zero) is NaN.
#[derive(Clone, Debug)]
pub(crate) struct FloatSums<const N: usize = 1> {
    lanes: [[f64; 8]; N],
    count: usize,
}

impl<const N: usize> Default for FloatSums<N> {
    fn default() -> Self {
        Self {
            lanes: [[0.0; 8]; N],
            count: 0,
        }
    }
}

impl<const N: usize> FloatSums<N> {
    #[inline]
    pub(crate) fn from_lanes(lanes: [[f64; 8]; N], count: usize) -> Self {
        Self { lanes, count }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(crate) fn push(&mut self, terms: [f64; N]) {
        for (sum, term) in self.lanes.iter_mut().zip(terms) {
            sum[self.count % 8] += term;
        }
        self.count += 1;
    }

    #[inline]
    pub(crate) fn push_long_pair(&mut self, x: i64, y: i64, terms: impl Fn(f64, f64) -> [f64; N]) {
        if num::is_ordinary_i64(x) && num::is_ordinary_i64(y) {
            self.push(terms(x as f64, y as f64));
        } else if x != i64::MIN && y != i64::MIN {
            let convert = |v| num::as_float(v, i64::MIN, i64::MAX);
            self.push(terms(convert(x), convert(y)));
        }
    }

    // Keep q's eight-lane cycle over accepted pairs. Widen both inputs
    // before any arithmetic, including when a product would overflow i64.
    pub(crate) fn add_long_pairs(&mut self, x: &[i64], y: &[i64], terms: impl Fn(f64, f64) -> [f64; N]) {
        debug_assert_eq!(x.len(), y.len());
        const BLOCK: usize = 128;
        let (a, tail_a) = x.as_chunks::<BLOCK>();
        let (b, tail_b) = y.as_chunks::<BLOCK>();
        for (xs, ys) in a.iter().zip(b) {
            let ordinary = |block: &[i64; BLOCK]| block.iter().fold(true, |ok, &v| ok & num::is_ordinary_i64(v));
            if self.count.is_multiple_of(8) && ordinary(xs) && ordinary(ys) {
                let mut lanes = self.lanes;
                for base in (0..BLOCK).step_by(8) {
                    for i in 0..8 {
                        let pair = terms(xs[base + i] as f64, ys[base + i] as f64);
                        for (lane, value) in lanes.iter_mut().zip(pair) {
                            lane[i] += value;
                        }
                    }
                }
                self.lanes = lanes;
                self.count += BLOCK;
            } else {
                for i in 0..BLOCK { self.push_long_pair(xs[i], ys[i], &terms); }
            }
        }
        for (&x, &y) in tail_a.iter().zip(tail_b) { self.push_long_pair(x, y, &terms); }
    }

    /// Append one physical partial in catalog order. Rotating by the
    /// accepted count preserves the existing partition merge order.
    #[inline]
    pub(crate) fn combine(&mut self, part: Self) {
        for (sum, add) in self.lanes.iter_mut().zip(part.lanes) {
            for (i, x) in add.into_iter().take(part.count).enumerate() {
                sum[(self.count + i) % 8] += x;
            }
        }
        self.count += part.count;
    }

    #[inline]
    pub(crate) fn totals(self) -> ([f64; N], usize) {
        (
            self.lanes.map(|a| a.into_iter().fold(0.0, |s, x| s + x)),
            self.count,
        )
    }

    pub(crate) fn add_pairs(
        &mut self,
        x: &Column,
        y: &Column,
        terms: impl Fn(f64, f64) -> [f64; N],
    ) -> Result<(), QError> {
        if x.len() != y.len() {
            return Err(length());
        }
        let pairs = Pairs {
            x: num::FloatSlice::new(x).ok_or_else(type_err)?,
            y: num::FloatSlice::new(y).ok_or_else(type_err)?,
            x_atom: false,
            y_atom: false,
            len: x.len(),
        };
        pairs.extend(self, terms);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum MomentPass {
    Sum,
    Centered { dense: bool },
}

// Build the two halves independently and visit both in input order.
fn valid_pair<T: Copy>(block: &[[T; 32]; 2], null: &impl Fn(T) -> bool) -> u64 {
    let mut low = 0u32;
    let mut high = 0u32;
    for (i, (&a, &b)) in block[0].iter().zip(&block[1]).enumerate() {
        low |= u32::from(!null(a)) << i;
        high |= u32::from(!null(b)) << i;
    }
    u64::from(low) | (u64::from(high) << 32)
}

/// Complete signed runs already have a direct conversion loop. Pack
/// only if at least half the sampled blocks mix present and missing
/// values. For cheaper narrow conversions, also require one missing
/// value in eight on average. Sampling only selects the loop.
fn scattered_nulls<T: Copy, const SIGNED: bool>(
    words: &[[T; 32]],
    null: &impl Fn(T) -> bool,
) -> bool {
    if words.len() < 8 {
        return false;
    }
    let mut gaps = 0;
    let mut mixed = 0;
    for i in 0..8 {
        // Sample through the last word so a short prefix cannot decide for the entire region.
        let word = &words[i * (words.len() - 1) / 7];
        for block in word.as_chunks::<8>().0 {
            let missing = block.iter().filter(|&&x| null(x)).count();
            gaps += missing;
            mixed += usize::from((1..8).contains(&missing));
        }
        if gaps > 96 {
            return false;
        }
    }
    !SIGNED || (mixed >= 16 && (size_of::<T>() == 8 || gaps >= 32))
}

impl FloatSums {
    pub(crate) fn finish(self) -> (f64, usize) {
        let ([total], n) = self.totals();
        (total, n)
    }

    pub(crate) fn from_column(column: &Column) -> Result<Self, QError> {
        if let Column::Floats(xs) = column {
            return Ok(super::reduce::sum_float_ordered(xs));
        }
        Self::mapped(column, MomentPass::Sum, |x| x)
    }

    /// A finite mean rules out integer infinities. The second pass
    /// still has to skip nulls unless the first pass accepted every row.
    fn mapped(column: &Column, pass: MomentPass, map: impl Fn(f64) -> f64) -> Result<Self, QError> {
        use num::FloatSlice as F;
        let dense = matches!(pass, MomentPass::Centered { dense: true });
        fn plain<T: Copy + Into<f64>>(
            xs: &[T],
            dense: bool,
            null: impl Fn(T) -> bool + Copy,
            map: impl Fn(f64) -> f64,
        ) -> FloatSums {
            FloatSums::reduce::<_, false>(
                xs,
                dense,
                null,
                |x| !null(x),
                Into::into,
                Into::into,
                map,
            )
        }
        // Keep the signed specializations out of the native Float reduction loop.
        #[inline(never)]
        fn signed<T: Copy + Into<i64>>(
            xs: &[T],
            null: T,
            inf: T,
            pass: MomentPass,
            map: impl Fn(f64) -> f64,
        ) -> FloatSums {
            let lo = null.into();
            let hi = inf.into();
            let is_null = |x: T| x.into() == lo;
            let cast = |x: T| x.into() as f64;
            match pass {
                MomentPass::Sum => FloatSums::reduce::<_, true>(
                    xs,
                    false,
                    is_null,
                    |x| x.into() > lo + 1 && x.into() < hi,
                    cast,
                    |x| num::as_float(x, null, inf),
                    map,
                ),
                MomentPass::Centered { dense } => FloatSums::reduce::<_, true>(
                    xs,
                    dense,
                    is_null,
                    |x| !is_null(x),
                    cast,
                    cast,
                    map,
                ),
            }
        }
        Ok(match F::new(column).ok_or_else(type_err)? {
            F::Bool(xs) => plain(xs, true, |_| false, map),
            F::Byte(xs) => plain(xs, true, |_| false, map),
            F::Short(xs) => signed(xs, i16::MIN, i16::MAX, pass, map),
            F::Int(xs) => signed(xs, i32::MIN, i32::MAX, pass, map),
            F::Long(xs) => signed(xs, i64::MIN, i64::MAX, pass, map),
            F::Real(xs) => plain(xs, dense, f32::is_nan, map),
            F::Float(xs) => plain(xs, dense, f64::is_nan, map),
        })
    }

    /*
     * A full block of ordinary inputs contributes one ordered add to
     * each lane. Keep null elision and integer infinities on the general
     * conversion path, numbering lanes by non-null values.
     */
    fn reduce<T: Copy, const SIGNED: bool>(
        values: &[T],
        known_dense: bool,
        null: impl Fn(T) -> bool,
        ordinary: impl Fn(T) -> bool,
        cast: impl Fn(T) -> f64,
        convert: impl Fn(T) -> f64,
        map: impl Fn(f64) -> f64,
    ) -> Self {
        let mut rest = values;
        let mut acc = [0.0; 8];
        let mut n = 0;
        while let Some((block, tail)) = rest.split_first_chunk::<8>() {
            if !known_dense && !block.iter().fold(true, |all, &x| all & ordinary(x)) {
                if block.iter().fold(true, |all, &x| all & null(x)) {
                    rest = tail;
                    continue;
                }
                break;
            }
            n += 8;
            for i in 0..8 {
                acc[i] += map(cast(block[i]));
            }
            rest = tail;
        }

        const WORD: usize = u32::BITS as usize;
        let (blocks, tail) = rest.as_chunks::<WORD>();
        let pack = SIGNED || size_of::<T>() == 8;
        let interval = if pack { 256 } else { usize::MAX };
        for region in blocks.chunks(interval) {
            let inputs = region.as_flattened();
            /*
             * Pack signed inputs and 64-bit floats. Recheck density
             * every 8,192 values. Rotate the sums so each packed block
             * starts at lane zero. Restore the original lane numbering
             * before adding the short suffix.
             */
            if pack && scattered_nulls::<_, SIGNED>(region, &null) {
                let offset = n % 8;
                acc.rotate_left(offset);
                let mut packed = [inputs[0]; 128];
                let mut held = 0;
                for chunk in inputs.chunks(120) {
                    // At most seven values carry over to the next batch.
                    for &x in chunk {
                        packed[held] = x;
                        held += usize::from(!null(x));
                    }
                    let (full, pending) = packed[..held].as_chunks::<8>();
                    for block in full {
                        if SIGNED && !block.iter().fold(true, |ok, &x| ok & ordinary(x)) {
                            for i in 0..8 {
                                acc[i] += map(convert(block[i]));
                            }
                        } else {
                            for i in 0..8 {
                                acc[i] += map(cast(block[i]));
                            }
                        }
                    }
                    let left = pending.len();
                    n += held - left;
                    packed.copy_within(held - left..held, 0);
                    held = left;
                }
                acc.rotate_right(offset);
                for &x in &packed[..held] {
                    acc[n % 8] += map(convert(x));
                    n += 1;
                }
                continue;
            }

            // Sample each group to choose direct iteration or a validity mask.
            for group in region.chunks(16) {
                let occupied = group[0].iter().filter(|&&x| !null(x)).count();
                if occupied > 3 * WORD / 4 {
                    for block in group.as_flattened().as_chunks::<8>().0 {
                        // Skip sentinel conversion for runs of ordinary signed integers.
                        if SIGNED && block.iter().fold(true, |all, &x| all & ordinary(x)) {
                            for i in 0..8 {
                                acc[(n + i) % 8] += map(cast(block[i]));
                            }
                            n += 8;
                        } else {
                            for &x in block.iter().filter(|&&x| !null(x)) {
                                acc[n % 8] += map(convert(x));
                                n += 1;
                            }
                        }
                    }
                } else {
                    let mut add = |x| {
                        let value = if SIGNED && ordinary(x) {
                            cast(x)
                        } else {
                            convert(x)
                        };
                        acc[n % 8] += map(value);
                        n += 1;
                    };
                    let mut words = group;
                    // Pair sparse masks for Int and Float inputs.
                    let pair_masks = matches!((SIGNED, size_of::<T>()), (true, 4) | (false, 8));
                    if pair_masks && occupied <= WORD / 4 {
                        let (pairs, single) = group.as_chunks::<2>();
                        for pair in pairs {
                            let mut valid = valid_pair(pair, &null);
                            while valid != 0 {
                                add(pair.as_flattened()[valid.trailing_zeros() as usize]);
                                valid &= valid - 1;
                            }
                        }
                        words = single;
                    }
                    for block in words {
                        let mut valid = 0u32;
                        for (i, x) in block.iter().enumerate() {
                            valid |= u32::from(!null(*x)) << i;
                        }
                        // Consume occupied positions in input order.
                        while valid != 0 {
                            add(block[valid.trailing_zeros() as usize]);
                            valid &= valid - 1;
                        }
                    }
                }
            }
        }
        for &x in tail.iter().filter(|&&x| !null(x)) {
            acc[n % 8] += map(convert(x));
            n += 1;
        }
        Self {
            lanes: [acc],
            count: n,
        }
    }
}

fn non_null(v: &[f64]) -> impl Iterator<Item = f64> + '_ {
    v.iter().copied().filter(|f| !f.is_nan())
}

/// The type a sum or running sum of type `t` returns.
pub(crate) fn sum_type(t: i16) -> Result<i16, QError> {
    Ok(match t {
        1 | 4 | 5 | 6 | 10 => 6,
        7..=9 => t,
        12..=19 => t,
        _ => return Err(type_err()),
    })
}

/// Products and running products accept numeric inputs only.
pub(crate) fn product_type(t: i16) -> Result<i16, QError> {
    match t {
        1 | 4..=6 => Ok(6),
        7..=9 => Ok(t),
        _ => Err(type_err()),
    }
}

/// The identity of `min` (`max` when `greatest`) for type `t`: the type's
/// infinity in the other direction.
pub(crate) fn extreme(t: i16, greatest: bool) -> Result<Value, QError> {
    Ok(match (t, greatest) {
        (1, g) => Value::Bool(!g),
        (4, true) | (10, true) => if t == 4 { Value::Byte(0) } else { Value::Char(0) },
        (4, false) => Value::Byte(255),
        (10, false) => Value::Char(255),
        (8, g) => Value::Real(if g { f32::NEG_INFINITY } else { f32::INFINITY }),
        (9 | 15, g) => num::atom_f(t, if g { f64::NEG_INFINITY } else { f64::INFINITY }),
        (5..=7 | 12..=14 | 16..=19, g) => num::atom_i(t, if g { i64::MIN + 1 } else { i64::MAX }),
        _ => return Err(type_err()),
    })
}

/// Aggregate a list of values (rows) with a binary verb.
fn fold(op: Builtin, values: &[Value]) -> Result<Value, QError> {
    let mut iter = values.iter();
    let Some(first) = iter.next() else { return Ok(Value::List(Vec::new().into())) };
    iter.try_fold(first.clone(), |acc, v| dyad(op, &acc, v))
}

/// Borrow native doubles directly. For other numeric inputs, keep the
/// conversion scratch independent of column length.
fn float_blocks(column: &Column, mut consume: impl FnMut(&[f64])) -> Result<(), QError> {
    let input = num::FloatSlice::new(column).ok_or_else(type_err)?;
    if let num::FloatSlice::Float(xs) = input {
        consume(xs);
    } else {
        const BLOCK: usize = 128;
        let mut buf = [0.0; BLOCK];
        for start in (0..column.len()).step_by(BLOCK) {
            let count = (column.len() - start).min(BLOCK);
            consume(input.block(start, false, &mut buf[..count]));
        }
    }
    Ok(())
}

pub(crate) fn multiply_floats(product: &mut f64, column: &Column) -> Result<(), QError> {
    float_blocks(column, |xs| {
        for x in non_null(xs) {
            *product *= x;
        }
    })
}

/// Test against zero in the storage type. NaNs and integer nulls are true,
/// while both signs of floating-point zero are false.
fn truth(column: &Column, any: bool) -> Result<bool, QError> {
    fn scan<T: PartialEq + Default>(xs: &[T], any: bool) -> bool {
        let zero = T::default();
        if any {
            xs.iter().any(|x| *x != zero)
        } else {
            xs.iter().all(|x| *x != zero)
        }
    }

    use Column as C;
    Ok(match column {
        C::Bools(v) => scan(v, any),
        C::Bytes(v) | C::Chars(v) => scan(v, any),
        C::Shorts(v) => scan(v, any),
        C::Ints(v) | C::Months(v) | C::Dates(v) | C::Minutes(v) | C::Seconds(v) | C::Times(v) => {
            scan(v, any)
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => scan(v, any),
        C::Reals(v) => scan(v, any),
        C::Floats(v) | C::Datetimes(v) => scan(v, any),
        _ => return Err(type_err()),
    })
}

/// Widen only participating items. Integer infinities retain their stored
/// value on this path and only the input type's null is skipped.
fn integer_aggregate(op: Builtin, c: &Column, result: i16) -> Result<Value, QError> {
    fn reduce<T: Copy + Eq + Into<i64>>(op: Builtin, values: &[T], null: Option<T>) -> Option<i64> {
        let xs = values
            .iter()
            .copied()
            .filter(|&x| Some(x) != null)
            .map(Into::into);
        match op {
            Builtin::Sum => Some(xs.fold(0, i64::wrapping_add)),
            Builtin::Prd => Some(xs.fold(1, i64::wrapping_mul)),
            Builtin::Min => xs.min(),
            Builtin::Max => xs.max(),
            _ => unreachable!("integer reduction"),
        }
    }

    use Column as C;
    let value = match c {
        C::Bools(v) => reduce(op, v, None),
        C::Bytes(v) | C::Chars(v) => reduce(op, v, None),
        C::Shorts(v) => reduce(op, v, Some(i16::MIN)),
        C::Ints(v) | C::Months(v) | C::Dates(v) | C::Minutes(v) | C::Seconds(v) | C::Times(v) => {
            reduce(op, v, Some(i32::MIN))
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => reduce(op, v, Some(i64::MIN)),
        _ => return Err(type_err()),
    };
    match value {
        Some(n) => Ok(num::atom_i(result, n)),
        None => extreme(result, op == Builtin::Max),
    }
}

fn column_aggregate(op: Builtin, s: &Simple) -> Result<Value, QError> {
    let t = s.t();
    let c = &s.col;
    match op {
        Builtin::Sum => {
            if let Column::Longs(values) = c {
                let total = super::reduce::sum_long_column(values, crate::pool::query_threads(0));
                return Ok(Value::Long(total));
            }
            let result = sum_type(t)?;
            if num::is_floaty(t) {
                Ok(num::atom_f(result, FloatSums::from_column(c)?.finish().0))
            } else {
                integer_aggregate(op, c, result)
            }
        }
        Builtin::Prd => {
            let result = product_type(t)?;
            if num::is_floaty(t) {
                let mut product = 1.0;
                multiply_floats(&mut product, c)?;
                Ok(num::atom_f(result, product))
            } else {
                integer_aggregate(op, c, result)
            }
        }
        Builtin::Min | Builtin::Max => {
            let greatest = op == Builtin::Max;
            if matches!(t, 2 | 11) {
                return Err(type_err());
            }
            if num::is_floaty(t) {
                let mut best = None;
                /*
                 * A later item replaces the best only when strictly better,
                 * so of equal items (such as 0.0 and -0.0) the first wins.
                 */
                float_blocks(c, |xs| {
                    for x in non_null(xs) {
                        if best.is_none_or(|b| if greatest { x > b } else { x < b }) {
                            best = Some(x);
                        }
                    }
                })?;
                return match best {
                    Some(f) => Ok(num::atom_f(t, f)),
                    None => extreme(t, greatest),
                };
            }
            integer_aggregate(op, c, t)
        }
        Builtin::Avg => {
            let (total, n) = FloatSums::from_column(c)?.finish();
            Ok(Value::Float(if n == 0 { f64::NAN } else { num::canonical(total / n as f64) }))
        }
        Builtin::Med => {
            let threads = crate::pool::query_threads(0);
            let median = match c {
                Column::Floats(xs) => Some(super::reduce::median_f64_slice(xs, threads)),
                Column::Longs(xs) => super::reduce::compact_median(xs, i64::MIN, i64::MAX, threads),
                Column::Ints(xs) => super::reduce::compact_median(xs, i32::MIN, i32::MAX, threads),
                _ => None,
            };
            if let Some(value) = median { return Ok(Value::Float(value)); }
            let mut v = num::floats(c).ok_or_else(type_err)?;
            if v.is_empty() {
                return Ok(Value::Float(f64::NAN));
            }
            let n = v.len();
            let mid = n / 2;
            let (left, &mut hi, _) = v.select_nth_unstable_by(mid, |a, b| num::float_order_exact(*a, *b));
            let m = if n % 2 == 1 {
                hi
            } else {
                let lo = left.iter().copied().max_by(|a, b| num::float_order_exact(*a, *b)).unwrap();
                (lo + hi) / 2.0
            };
            Ok(Value::Float(num::canonical(m)))
        }
        Builtin::Var | Builtin::Svar | Builtin::Dev | Builtin::Sdev => {
            let var = variance(c, matches!(op, Builtin::Svar | Builtin::Sdev))?;
            Ok(Value::Float(num::canonical(if matches!(op, Builtin::Dev | Builtin::Sdev) { var.sqrt() } else { var })))
        }
        Builtin::Any | Builtin::All => truth(c, op == Builtin::Any).map(Value::Bool),
        _ => Err(type_err()),
    }
}

/// Exact power-of-two scaling (2^-550 / 2^+550) used by `VarState` when large
/// finite inputs (|x| >= 1e130) would otherwise overflow intermediate `d*d` or
/// `sum_d2` sums to `+inf`.
const VAR_SCALE_DOWN: f64 = f64::from_bits((1023u64 - 550) << 52);
const VAR_SCALE_UP: f64 = f64::from_bits((1023u64 + 550) << 52);
const VAR_SCALE_THRESHOLD: f64 = 1.0e130;

// q 4.1 treats a nonempty set of entirely null squared deviations as
// zero dispersion. A sample still needs two non-null inputs.
fn empty_deviations(count: u64, sample: bool) -> f64 {
    if count <= u64::from(sample) { f64::NAN } else { 0.0 }
}

/// Parallel-mergeable shifted sum-of-squares accumulator for q
/// `var`/`svar`/`dev`/`sdev` across chunks, groups, and HDB partitions.
/// Uses zero per-row divisions, re-centers the anchor after the first 16
/// finite samples to prevent outlier bias, combines chunks via Chan's formula,
/// and tracks +/-inf counts for exact q infinity semantics (`var 0w 1.0 -> 0w`,
/// `svar enlist 0w -> 0n`).
#[derive(Clone, Default)]
pub(crate) struct VarState {
    count: u64,
    anchor: f64,
    sum_d: f64,
    sum_d2: f64,
    pos_inf: u64,
    neg_inf: u64,
    scaled: bool,
}

impl VarState {
    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0 && self.pos_inf == 0 && self.neg_inf == 0
    }

    #[cold]
    #[inline(never)]
    fn enable_scaling(&mut self) {
        if !self.scaled {
            self.anchor *= VAR_SCALE_DOWN;
            self.sum_d *= VAR_SCALE_DOWN;
            self.sum_d2 = (self.sum_d2 * VAR_SCALE_DOWN) * VAR_SCALE_DOWN;
            self.scaled = true;
        }
    }

    #[inline(always)]
    fn clamp_m2(sum_d2: f64, sum_d: f64, n: f64) -> f64 {
        // Keep the established rounding order on ordinary inputs.
        let square = sum_d * sum_d;
        let correction = if square.is_finite() { square / n } else { (sum_d / n) * sum_d };
        let raw = sum_d2 - correction;
        if raw < 0.0 { 0.0 } else { raw }
    }

    #[inline(always)]
    pub(crate) fn push(&mut self, f: f64) {
        if f.is_finite() {
            if !self.scaled && f.abs() >= VAR_SCALE_THRESHOLD {
                self.enable_scaling();
            }
            let f = if self.scaled { f * VAR_SCALE_DOWN } else { f };
            if self.count == 0 {
                self.anchor = f;
                self.count = 1;
                return;
            }
            let d = f - self.anchor;
            self.count += 1;
            self.sum_d += d;
            self.sum_d2 = d.mul_add(d, self.sum_d2);
            if self.count == 16 {
                let n = 16.0;
                let mean = self.anchor + self.sum_d / n;
                let m2 = Self::clamp_m2(self.sum_d2, self.sum_d, n);
                self.anchor = mean;
                self.sum_d = 0.0;
                self.sum_d2 = m2;
            }
        } else if f.is_infinite() {
            if f > 0.0 {
                self.pos_inf += 1;
            } else {
                self.neg_inf += 1;
            }
        }
    }

    pub(crate) fn combine(&mut self, mut other: Self) {
        self.pos_inf += other.pos_inf;
        self.neg_inf += other.neg_inf;
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            self.count = other.count;
            self.anchor = other.anchor;
            self.sum_d = other.sum_d;
            self.sum_d2 = other.sum_d2;
            self.scaled = other.scaled;
            return;
        }
        if self.scaled != other.scaled {
            if self.scaled {
                other.enable_scaling();
            } else {
                self.enable_scaling();
            }
        }
        let n_a = self.count as f64;
        let n_b = other.count as f64;
        let n = n_a + n_b;
        // Subtract the anchors before adding their small mean corrections.
        // Rounding two means near 1e9 first loses bits of their difference.
        let offset_a = self.sum_d / n_a;
        let delta = (other.anchor - self.anchor) + (other.sum_d / n_b - offset_a);
        let m2_a = Self::clamp_m2(self.sum_d2, self.sum_d, n_a);
        let m2_b = Self::clamp_m2(other.sum_d2, other.sum_d, n_b);
        let shift = offset_a + delta * (n_b / n);
        let anchor = self.anchor + shift;
        // Preserve the rounding residual for subsequent merges. sum_d2 is
        // expressed about the stored anchor, not the unrounded mean.
        let residual = shift - (anchor - self.anchor);
        self.anchor = anchor;
        self.sum_d = n * residual;
        self.sum_d2 = m2_a + m2_b + delta * delta * (n_a * n_b / n) + self.sum_d * residual;
        self.count += other.count;
    }

    /// Single-pass 8-lane SIMD-friendly variance accumulation over `&[f64]`.
    /// Uses the mean of the first <=16 finite elements as shift anchor, then runs
    /// 8 independent FMA accumulators (zero loop-carried FADD chain, zero branch
    /// on finite blocks) while handling NaN and +/-inf with exact q semantics.
    pub(crate) fn from_float_slice(xs: &[f64]) -> Self {
        let mut st = Self::default();
        let mut idx = 0usize;
        while idx < xs.len() && st.count < 16 {
            st.push(xs[idx]);
            idx += 1;
        }
        if idx >= xs.len() {
            return st;
        }
        if st.scaled {
            for &f in &xs[idx..] {
                st.push(f);
            }
            return st;
        }
        let anchor = st.anchor;
        let mut sd = [0.0f64; 8];
        let mut sd2 = [0.0f64; 8];
        let mut extra_count = 0u64;
        let (chunks, tail) = xs[idx..].as_chunks::<8>();
        for block in chunks {
            let mut all_fin = true;
            for &f in block {
                all_fin &= f.is_finite();
            }
            if all_fin {
                for j in 0..8 {
                    let d = block[j] - anchor;
                    sd[j] += d;
                    sd2[j] = d.mul_add(d, sd2[j]);
                }
                extra_count += 8;
            } else {
                for &f in block {
                    if f.is_finite() {
                        let d = f - anchor;
                        sd[0] += d;
                        sd2[0] = d.mul_add(d, sd2[0]);
                        extra_count += 1;
                    } else if f.is_infinite() {
                        if f > 0.0 {
                            st.pos_inf += 1;
                        } else {
                            st.neg_inf += 1;
                        }
                    }
                }
            }
        }
        for &f in tail {
            if f.is_finite() {
                let d = f - anchor;
                sd[0] += d;
                sd2[0] = d.mul_add(d, sd2[0]);
                extra_count += 1;
            } else if f.is_infinite() {
                if f > 0.0 {
                    st.pos_inf += 1;
                } else {
                    st.neg_inf += 1;
                }
            }
        }
        st.count += extra_count;
        st.sum_d += sd.into_iter().sum::<f64>();
        st.sum_d2 += sd2.into_iter().sum::<f64>();
        if !st.sum_d.is_finite() || !st.sum_d2.is_finite() {
            let mut scaled = Self::default();
            scaled.enable_scaling();
            for &f in xs {
                scaled.push(f);
            }
            return scaled;
        }
        st
    }

    pub(crate) fn from_float_slice_parallel(xs: &[f64], threads: usize) -> Self {
        if xs.is_empty() {
            return Self::default();
        }
        if threads <= 1 || xs.len() < 65_536 {
            return Self::from_float_slice(xs);
        }
        let parts = crate::pool::map_chunks(xs.len(), 64, 65_536, threads, |r| {
            Self::from_float_slice(&xs[r])
        });
        let mut iter = parts.into_iter();
        let mut acc = iter.next().unwrap_or_default();
        for p in iter {
            acc.combine(p);
        }
        acc
    }

    pub(crate) fn from_long_slice_parallel(xs: &[i64], threads: usize) -> Self {
        let scan = |slice: &[i64]| {
            let mut st = Self::default();
            let mut idx = 0usize;
            while idx < slice.len() && st.count < 16 {
                let v = slice[idx];
                if v != i64::MIN {
                    let f = if v == i64::MAX {
                        f64::INFINITY
                    } else if v == i64::MIN + 1 {
                        f64::NEG_INFINITY
                    } else {
                        v as f64
                    };
                    st.push(f);
                }
                idx += 1;
            }
            if idx >= slice.len() {
                return st;
            }
            let anchor = st.anchor;
            let mut sd = [0.0f64; 8];
            let mut sd2 = [0.0f64; 8];
            let mut extra_count = 0u64;
            let (chunks, tail) = slice[idx..].as_chunks::<8>();
            for block in chunks {
                let mut all_fin = true;
                for &v in block {
                    all_fin &= v != i64::MIN && v != i64::MAX && v != i64::MIN + 1;
                }
                if all_fin {
                    for j in 0..8 {
                        let d = block[j] as f64 - anchor;
                        sd[j] += d;
                        sd2[j] = d.mul_add(d, sd2[j]);
                    }
                    extra_count += 8;
                } else {
                    for &v in block {
                        if v != i64::MIN {
                            if v == i64::MAX {
                                st.pos_inf += 1;
                            } else if v == i64::MIN + 1 {
                                st.neg_inf += 1;
                            } else {
                                let d = v as f64 - anchor;
                                sd[0] += d;
                                sd2[0] = d.mul_add(d, sd2[0]);
                                extra_count += 1;
                            }
                        }
                    }
                }
            }
            for &v in tail {
                if v != i64::MIN {
                    if v == i64::MAX {
                        st.pos_inf += 1;
                    } else if v == i64::MIN + 1 {
                        st.neg_inf += 1;
                    } else {
                        let d = v as f64 - anchor;
                        sd[0] += d;
                        sd2[0] = d.mul_add(d, sd2[0]);
                        extra_count += 1;
                    }
                }
            }
            st.count += extra_count;
            st.sum_d += sd.into_iter().sum::<f64>();
            st.sum_d2 += sd2.into_iter().sum::<f64>();
            st
        };
        if xs.is_empty() {
            return Self::default();
        }
        if threads <= 1 || xs.len() < 65_536 {
            return scan(xs);
        }
        let parts = crate::pool::map_chunks(xs.len(), 64, 65_536, threads, |r| scan(&xs[r]));
        let mut iter = parts.into_iter();
        let mut acc = iter.next().unwrap_or_default();
        for p in iter {
            acc.combine(p);
        }
        acc
    }

    pub(crate) fn finish(&self, sample: bool, sqrt: bool) -> f64 {
        if self.pos_inf != 0 || self.neg_inf != 0 {
            if self.count == 0 || (self.pos_inf != 0 && self.neg_inf != 0) {
                return empty_deviations(self.count + self.pos_inf + self.neg_inf, sample);
            }
            return f64::INFINITY;
        }
        if self.count <= u64::from(sample) {
            return f64::NAN;
        }
        let n = self.count as f64;
        let mut m2 = Self::clamp_m2(self.sum_d2, self.sum_d, n);
        if self.scaled {
            // Match q's overflow boundaries for the sum and the centered
            // sum of squares, before applying the population/sample divisor.
            if ((self.anchor * n + self.sum_d) * VAR_SCALE_UP).is_infinite() {
                return f64::INFINITY;
            }
            m2 = (m2 * VAR_SCALE_UP) * VAR_SCALE_UP;
        }
        let var = m2 / if sample { n - 1.0 } else { n };
        num::canonical(if sqrt { var.sqrt() } else { var })
    }
}

/// Variance as q takes it: the average squared deviation from the mean,
/// skipping deviations that are null (as an infinite item makes them).
fn variance(column: &Column, sample: bool) -> Result<f64, QError> {
    let threads = crate::pool::query_threads(0);
    if let Column::Floats(xs) = column
        && threads > 1
        && xs.len() >= 131_072
    {
        let (sum, n) = super::reduce::sum_float_ordered(xs).finish();
        if n == 0 {
            return Ok(f64::NAN);
        }
        let mean = sum / n as f64;
        let parts = crate::pool::map_chunks(xs.len(), 64, 65_536, threads, |r| {
            let mut s = FloatSums::<1>::default();
            if mean.is_finite() {
                for &x in &xs[r] {
                    if !x.is_nan() {
                        let d = x - mean;
                        s.push([d * d]);
                    }
                }
            } else {
                for &x in &xs[r] {
                    if !x.is_nan() {
                        let d = (x - mean) * (x - mean);
                        if !d.is_nan() {
                            s.push([d]);
                        }
                    }
                }
            }
            s
        });
        let mut iter = parts.into_iter();
        let mut acc = iter.next().unwrap_or_default();
        for p in iter {
            acc.combine(p);
        }
        let (total, m) = acc.finish();
        if m == 0 {
            return Ok(empty_deviations(n as u64, sample));
        }
        let m = m as f64;
        return Ok(if sample { total / (m - 1.0) } else { total / m });
    }
    let (sum, n) = FloatSums::from_column(column)?.finish();
    if n == 0 {
        return Ok(f64::NAN);
    }
    let mean = sum / n as f64;
    /*
     * Number lanes after filtering each pass. Infinite inputs can make
     * the number of non-null squares smaller than the original count.
     * A finite mean cannot turn a non-null input into a null square.
     * Reuse the first pass’s density check only on that path.
     */
    let squares = if mean.is_finite() {
        let pass = MomentPass::Centered {
            dense: n == column.len(),
        };
        FloatSums::mapped(column, pass, |x| (x - mean) * (x - mean))?
    } else {
        let mut squares = FloatSums::default();
        float_blocks(column, |xs| {
            for x in non_null(xs) {
                let d = (x - mean) * (x - mean);
                if !d.is_nan() {
                    squares.push([d]);
                }
            }
        })?;
        squares
    };
    let (total, m) = squares.finish();
    if m == 0 {
        return Ok(empty_deviations(n as u64, sample));
    }
    let m = m as f64;
    Ok(if sample { total / (m - 1.0) } else { total / m })
}

/// `sum prd min max avg med var svar dev sdev any all`.
pub(crate) fn aggregate(op: Builtin, x: &Value) -> Result<Value, QError> {
    match x {
        Value::Dict(d) => aggregate(op, d.values()),
        Value::Table(t) => {
            let values = t.columns().iter().map(|(_, c)| aggregate(op, &Value::column(c.clone()))).collect::<Result<Vec<_>, _>>()?;
            dict(super::names_of(t), Value::from_items(values))
        }
        Value::Vector(_) => column_aggregate(op, &simple(x)?),
        Value::List(items) => {
            let verb = match op {
                Builtin::Sum => Builtin::Add,
                Builtin::Prd => Builtin::Multiply,
                Builtin::Min | Builtin::All => Builtin::And,
                Builtin::Max | Builtin::Any => Builtin::Or,
                Builtin::Avg => {
                    if items.is_empty() {
                        return Ok(Value::Float(f64::NAN));
                    }
                    let total = fold(Builtin::Add, items)?;
                    return dyad(Builtin::Divide, &total, &Value::Long(items.len() as i64));
                }
                _ => {
                    // Statistics of a list of rows are taken column by column.
                    if items.is_empty() {
                        return Ok(Value::Float(f64::NAN));
                    }
                    let columns = list::flip(x)?;
                    let results = super::items(&columns).ok_or_else(type_err)?.iter().map(|c| aggregate(op, c)).collect::<Result<Vec<_>, _>>()?;
                    return Ok(Value::from_items(results));
                }
            };
            if items.is_empty() {
                return Ok(match op {
                    Builtin::Any => Value::Bool(false),
                    Builtin::All => Value::Bool(true),
                    _ => Value::List(Vec::new().into()),
                });
            }
            fold(verb, items)
        }
        atom if Simple::of(atom).is_some() => {
            let s = simple(atom)?;
            match op {
                Builtin::Avg | Builtin::Med | Builtin::Var | Builtin::Svar | Builtin::Dev | Builtin::Sdev | Builtin::Any | Builtin::All => {
                    column_aggregate(op, &s)
                }
                Builtin::Sum | Builtin::Prd | Builtin::Min | Builtin::Max => {
                    column_aggregate(op, &Simple { col: s.col, atom: false })
                }
                _ => Err(type_err()),
            }
        }
        _ => Err(type_err()),
    }
}

/// Store each prefix in the widened input buffer. Nulls count as zero.
fn running_sum(s: &Simple) -> Result<Column, QError> {
    let t = s.t();
    if t == 10 {
        return Err(type_err());
    }
    let result = sum_type(t)?;
    Ok(if num::is_floaty(t) {
        let mut v = num::floats(&s.col).unwrap();
        let mut acc = 0.0;
        for f in &mut v {
            if !f.is_nan() {
                acc += *f;
            }
            *f = acc;
        }
        num::column_f(result, v)
    } else {
        let mut v = num::ints(&s.col).ok_or_else(type_err)?;
        let mut acc = 0i64;
        for n in &mut v {
            if *n != i64::MIN {
                acc = acc.wrapping_add(*n);
            }
            *n = acc;
        }
        num::column_i(result, v)
    })
}

/// Keep one ordered prefix across blocks. Missing rows repeat the preceding
/// mean and a missing prefix stays null until its first value.
fn running_average(column: &Column) -> Result<Column, QError> {
    let mut prefix = (0.0, 0usize);
    let mut out = Vec::new();
    float_blocks(column, |values| {
        if out.is_empty() {
            out.reserve_exact(column.len());
        }
        let (mut total, mut count) = prefix;
        // A single null only sends its own group of 16 rows through the mixed loop.
        for chunk in values.chunks(16) {
            let present = chunk.iter().filter(|x| !x.is_nan()).count();
            if present == 0 {
                let previous = out.last().copied().unwrap_or(f64::NAN);
                out.resize(out.len() + chunk.len(), previous);
            } else if present == chunk.len() {
                out.extend(chunk.iter().enumerate().map(|(i, &x)| {
                    total += x;
                    total / (count + i + 1) as f64
                }));
                count += chunk.len();
            } else {
                out.extend(chunk.iter().map(|&x| {
                    if !x.is_nan() {
                        total += x;
                        count += 1;
                    }
                    if count == 0 {
                        f64::NAN
                    } else {
                        total / count as f64
                    }
                }));
            }
        }
        prefix = (total, count);
    })?;
    Ok(Column::Floats(out.into()))
}

fn running_column(op: Builtin, x: &Value) -> Result<Value, QError> {
    let s = simple(x)?;
    let t = s.t();
    Ok(Value::Vector(match op {
        Builtin::Sums => running_sum(&s)?,
        Builtin::Prds => {
            let result = product_type(t)?;
            if num::is_floaty(t) {
                let mut acc = 1.0;
                num::column_f(result, num::floats(&s.col).unwrap().into_iter().map(|f| { if !f.is_nan() { acc *= f; } acc }).collect())
            } else {
                let mut acc = 1i64;
                num::column_i(result, num::ints(&s.col).unwrap().into_iter().map(|n| { if n != i64::MIN { acc = acc.wrapping_mul(n); } acc }).collect())
            }
        }
        Builtin::Maxs | Builtin::Mins => {
            let greatest = op == Builtin::Maxs;
            if num::is_floaty(t) {
                // Retain the floating min/max tie rule for signed zeros.
                let mut acc = if greatest { f64::NEG_INFINITY } else { f64::INFINITY };
                num::column_f(t, num::floats(&s.col).unwrap().into_iter().map(|f| {
                    if !f.is_nan() { acc = if greatest { acc.max(f) } else { acc.min(f) }; }
                    acc
                }).collect())
            } else {
                column_extreme(&s, s.col.len(), greatest)?
            }
        }
        Builtin::Avgs => running_average(&s.col)?,
        Builtin::Ratios => {
            let mut out = Vec::new();
            let mut previous = None;
            float_blocks(&s.col, |xs| {
                let Some(&first) = xs.first() else { return };
                // Only the first ratio in a block can need the preceding block.
                let start = match previous {
                    Some(last) => first / last,
                    None => {
                        out.reserve_exact(s.col.len());
                        first
                    }
                };
                out.push(num::canonical(start));
                out.extend(xs.windows(2).map(|pair| num::canonical(pair[1] / pair[0])));
                previous = xs.last().copied();
            })?;
            Column::Floats(out.into())
        }
        _ => return Err(type_err()),
    }))
}

/// Compare adjacent items without expanding a column into atoms. The first
/// item always starts a run, including when it is null.
fn differ(x: &Value) -> Value {
    use Column as C;

    fn adjacent<T>(xs: &[T], same: impl Fn(&T, &T) -> bool) -> Value {
        let mut out = Vec::with_capacity(xs.len());
        if !xs.is_empty() {
            out.push(true);
            out.extend(xs.windows(2).map(|p| !same(&p[1], &p[0])));
        }
        Value::Vector(C::Bools(out.into()))
    }

    let c = match x {
        Value::Vector(c) => c,
        Value::List(xs) => return adjacent(xs, matches),
        _ => return Value::Bool(false),
    };
    match c {
        C::Bools(xs) => adjacent(xs, PartialEq::eq),
        C::Guids(xs) => adjacent(xs, PartialEq::eq),
        C::Bytes(xs) | C::Chars(xs) => adjacent(xs, PartialEq::eq),
        C::Shorts(xs) => adjacent(xs, PartialEq::eq),
        // All enum rows share the same domain. Compare stored ordinals.
        C::Ints(xs)
        | C::Months(xs)
        | C::Dates(xs)
        | C::Minutes(xs)
        | C::Seconds(xs)
        | C::Times(xs)
        | C::Enums(_, xs) => adjacent(xs, PartialEq::eq),
        C::Longs(xs) | C::Timestamps(xs) | C::Timespans(xs) => adjacent(xs, PartialEq::eq),
        C::Symbols(xs) => adjacent(xs, PartialEq::eq),
        C::Reals(xs) => adjacent(xs, |&a, &b| num::tolerant_eq(f64::from(a), f64::from(b))),
        C::Floats(xs) | C::Datetimes(xs) => adjacent(xs, |&a, &b| num::tolerant_eq(a, b)),
        C::Mixed(xs) => adjacent(xs, matches),
        C::NestedTable(_) => adjacent(&items(x).expect("a vector"), matches),
    }
}

/// `sums prds maxs mins avgs deltas ratios differ`.
pub(crate) fn running(op: Builtin, x: &Value) -> Result<Value, QError> {
    match x {
        Value::Dict(d) => return dict(d.keys().clone(), running(op, d.values())?),
        Value::Table(t) => return list::map_columns(t, |c| running(op, c)),
        _ => {}
    }
    match op {
        Builtin::Differ => return Ok(differ(x)),
        Builtin::Deltas => {
            let Some(count) = x.list_count() else { return Ok(x.clone()) };
            if count == 0 {
                return Ok(x.clone());
            }
            let previous = match x {
                Value::Vector(c) => {
                    if let Some(changes) = num::deltas(c) {
                        return Ok(Value::Vector(changes));
                    }
                    let zero = num::atom_i(c.type_code(), 0);
                    let mut shifted = list::shift(x, 1)?;
                    if let Value::Vector(col) = &mut shifted {
                        col.set(0, &zero);
                    }
                    shifted
                }
                Value::List(items) => {
                    let first = super::prototype(&items[0]);
                    let first = match &items[0] {
                        v @ Value::Vector(_) => dyad(Builtin::Multiply, &Value::Long(0), v).unwrap_or(first),
                        v => dyad(Builtin::Multiply, &Value::Long(0), v).unwrap_or(first),
                    };
                    let mut shifted = vec![first];
                    shifted.extend(items[..items.len() - 1].iter().cloned());
                    Value::List(shifted.into())
                }
                _ => return Err(type_err()),
            };
            return dyad(Builtin::Subtract, x, &previous);
        }
        _ => {}
    }
    match x {
        Value::Vector(_) => running_column(op, x),
        Value::List(items) => {
            let verb = match op {
                Builtin::Sums => Builtin::Add,
                Builtin::Prds => Builtin::Multiply,
                Builtin::Maxs => Builtin::Or,
                Builtin::Mins => Builtin::And,
                Builtin::Ratios => Builtin::Divide,
                _ => return Err(type_err()),
            };
            let mut out: Vec<Value> = Vec::with_capacity(items.len());
            for item in items {
                let next = match out.last() {
                    None => item.clone(),
                    Some(previous) if op == Builtin::Ratios => dyad(verb, item, previous)?,
                    Some(previous) => dyad(verb, previous, item)?,
                };
                out.push(next);
            }
            Ok(Value::from_items(out))
        }
        atom if Simple::of(atom).is_some() => {
            let column = running_column(op, &Value::Vector(Column::singleton(atom).unwrap()))?;
            Ok(match column { Value::Vector(c) => c.item(0), v => v })
        }
        _ => Err(type_err()),
    }
}

struct Pairs<'a> {
    x: num::FloatSlice<'a>,
    y: num::FloatSlice<'a>,
    x_atom: bool,
    y_atom: bool,
    len: usize,
}

impl Pairs<'_> {
    fn sums<const N: usize>(&self, terms: impl Fn(f64, f64) -> [f64; N]) -> ([f64; N], f64) {
        let mut sums = FloatSums::default();
        self.extend(&mut sums, terms);
        let (totals, n) = sums.totals();
        (totals, n as f64)
    }

    fn extend<const N: usize>(
        &self,
        sums: &mut FloatSums<N>,
        terms: impl Fn(f64, f64) -> [f64; N],
    ) {
        if !self.x_atom && !self.y_atom
            && let (num::FloatSlice::Long(x), num::FloatSlice::Long(y)) = (self.x, self.y)
        {
            sums.add_long_pairs(x, y, terms);
            return;
        }
        const BLOCK: usize = 128;
        let mut a = [0.0; BLOCK];
        let mut b = [0.0; BLOCK];
        for start in (0..self.len).step_by(BLOCK) {
            let count = (self.len - start).min(BLOCK);
            let xs = self.x.block(start, self.x_atom, &mut a[..count]);
            let ys = self.y.block(start, self.y_atom, &mut b[..count]);
            for (&x, &y) in xs.iter().zip(ys) {
                if x.is_nan() || y.is_nan() {
                    continue;
                }
                sums.push(terms(x, y));
            }
        }
    }
}

/// `wsum wavg cov scov cor`.
pub(crate) fn pairwise(op: Builtin, x: &Value, y: &Value) -> Result<Value, QError> {
    let both_vectors = matches!((x, y), (Value::Vector(_), Value::Vector(_)));
    match op {
        Builtin::Wsum if !both_vectors => return aggregate(Builtin::Sum, &dyad(Builtin::Multiply, x, y)?),
        Builtin::Wavg if !both_vectors || matches!(y, Value::List(_)) => {
            let total = aggregate(Builtin::Sum, &dyad(Builtin::Multiply, x, y)?)?;
            let weight = match x {
                Value::Vector(_) => aggregate(Builtin::Sum, x)?,
                _ => dyad(Builtin::Multiply, x, &Value::Long(y.list_count().unwrap_or(1) as i64))?,
            };
            return dyad(Builtin::Divide, &total, &weight);
        }
        _ => {}
    }
    if let (Some(a), Some(b)) = (x.list_count(), y.list_count())
        && a != b
    {
        return Err(length());
    }
    let (a, b) = (simple(x)?, simple(y)?);
    let len = num::conform(&a, &b)?.0;
    let threads = crate::pool::query_threads(0);
    if !a.atom && !b.atom {
        match (op, &a.col, &b.col) {
            (Builtin::Wsum, Column::Longs(ls), Column::Floats(fs)) => {
                let total = super::reduce::sum_mul_float_long(fs, ls, false, threads).finish().0;
                return Ok(Value::Float(num::canonical(total)));
            }
            (Builtin::Wsum, Column::Floats(fs), Column::Longs(ls)) => {
                let total = super::reduce::sum_mul_float_long(fs, ls, false, threads).finish().0;
                return Ok(Value::Float(num::canonical(total)));
            }
            (Builtin::Wsum, Column::Floats(xs), Column::Floats(ys)) => {
                let total = super::reduce::sum_mul_float_float(xs, ys, false, threads).finish().0;
                return Ok(Value::Float(num::canonical(total)));
            }
            (Builtin::Wavg, Column::Longs(ws), Column::Floats(vs)) => {
                let ([total, weight], _) = super::reduce::wavg_long_float(ws, vs, threads).totals();
                return Ok(Value::Float(num::canonical(total / weight)));
            }
            _ => {}
        }
    }
    let pairs = Pairs {
        x: num::FloatSlice::new(&a.col).ok_or_else(type_err)?,
        y: num::FloatSlice::new(&b.col).ok_or_else(type_err)?,
        x_atom: a.atom,
        y_atom: b.atom,
        len,
    };
    let result = match op {
        Builtin::Wsum => pairs.sums(|x, y| [x * y]).0[0],
        Builtin::Wavg => {
            let ([total, weight], _) = pairs.sums(|x, y| [x * y, x]);
            total / weight
        }
        Builtin::Cov | Builtin::Scov => {
            let ([sx, sy], n) = pairs.sums(|x, y| [x, y]);
            let (mx, my) = (sx / n, sy / n);
            let ([s], _) = pairs.sums(|x, y| [(x - mx) * (y - my)]);
            let cov = s / n;
            if op == Builtin::Scov {
                cov * n / (n - 1.0)
            } else {
                cov
            }
        }
        Builtin::Cor => {
            let ([sx, sy, sxy, sxx, syy], n) = pairs.sums(|x, y| [x, y, x * y, x * x, y * y]);
            (sxy - sx * sy / n) / ((sxx - sx * sx / n) * (syy - sy * sy / n)).sqrt()
        }
        _ => return Err(type_err()),
    };
    Ok(Value::Float(num::canonical(result)))
}

/// Keep full-width counts for the means. Only mcount narrows the result.
fn window_counts(nulls: &[bool], n: i64) -> impl ExactSizeIterator<Item = i64> + '_ {
    let width = n.max(0) as usize;
    let mut active = 0i64;
    (0..nulls.len()).map(move |i| {
        active += i64::from(!nulls[i]);
        if let Some(old) = i.checked_sub(width) {
            active -= i64::from(!nulls[old]);
        }
        active
    })
}

fn window_sums(column: &Column, n: i64, map: impl Fn(f64) -> f64) -> Result<Vec<f64>, QError> {
    /*
     * q's own definition, `msum:{y-(-x)_(0*x#y),y:sums y}`: the running
     * sums less the running sums `x` places earlier, the first `x` of them
     * replaced by zero times themselves. It keeps q's rounding (a large
     * value's sum leaves small ones behind it as q's does) and q's nulls
     * where an infinity enters (`2 mavg 0w 1 1` is three nulls).
     */
    let mut sums = Vec::with_capacity(column.len());
    let mut acc = 0.0;
    float_blocks(column, |values| {
        for &value in values {
            let f = map(value);
            if !f.is_nan() {
                acc += f;
            }
            sums.push(acc);
        }
    })?;
    // Work backwards so every earlier prefix survives until its last use.
    let width = usize::try_from(n).unwrap_or(0);
    for i in (0..sums.len()).rev() {
        let earlier = if i < width {
            num::float_op(Builtin::Multiply, 0.0, sums[i])
        } else {
            sums[i - width]
        };
        sums[i] = num::float_op(Builtin::Subtract, sums[i], earlier);
    }
    Ok(sums)
}

/// Single-pass, zero-null-mask, L1 ring-buffer moving average on `&[f64]`.
/// Bit-for-bit identical to q's `msum / mcount` prefix-sum definition (including
/// rounding, `0w` propagation, and negative NaN signs) while eliminating the
/// `Vec<bool>` null mask and 3 full memory passes.
fn mavg_float_ring(xs: &[f64], width: usize) -> Vec<f64> {
    let len = xs.len();
    let mut out: Vec<f64> = Vec::with_capacity(len);
    let out_ptr = out.as_mut_ptr();
    let mut ring = vec![0.0f64; width];
    let mut acc = 0.0f64;
    let mut active = 0i64;
    let head = width.min(len);
    for i in 0..head {
        let f = xs[i];
        if !f.is_nan() {
            acc += f;
            active += 1;
        }
        ring[i] = acc;
        let earlier = num::float_op(Builtin::Multiply, 0.0, acc);
        let diff = num::float_op(Builtin::Subtract, acc, earlier);
        let val = if diff.is_nan() {
            diff
        } else {
            num::canonical(diff / active as f64)
        };
        unsafe { out_ptr.add(i).write(val); }
    }
    let mut slot = 0usize;
    let mut denom = active as f64;
    for i in head..len {
        let f = xs[i];
        let old = xs[i - width];
        let prev_sum = ring[slot];
        let val = if f.is_finite() && !old.is_nan() && acc.is_finite() {
            acc += f;
            ring[slot] = acc;
            (acc - prev_sum) / denom
        } else {
            if !f.is_nan() {
                acc += f;
                active += 1;
            }
            if !old.is_nan() {
                active -= 1;
            }
            denom = active as f64;
            ring[slot] = acc;
            let diff = num::float_op(Builtin::Subtract, acc, prev_sum);
            if diff.is_nan() {
                diff
            } else {
                num::canonical(diff / denom)
            }
        };
        slot += 1;
        if slot == width {
            slot = 0;
        }
        unsafe { out_ptr.add(i).write(val); }
    }
    unsafe { out.set_len(len); }
    out
}

/// Single-pass L1 ring-buffer moving sum on `&[f64]`, bit-for-bit identical to
/// `window_sums` with zero intermediate prefix allocation.
fn msum_float_ring(xs: &[f64], width: usize) -> Vec<f64> {
    let len = xs.len();
    let mut out: Vec<f64> = Vec::with_capacity(len);
    let out_ptr = out.as_mut_ptr();
    let mut ring = vec![0.0f64; width];
    let mut acc = 0.0f64;
    let head = width.min(len);
    for i in 0..head {
        let f = xs[i];
        if !f.is_nan() {
            acc += f;
        }
        ring[i] = acc;
        let earlier = num::float_op(Builtin::Multiply, 0.0, acc);
        let diff = num::float_op(Builtin::Subtract, acc, earlier);
        unsafe { out_ptr.add(i).write(diff); }
    }
    let mut slot = 0usize;
    for (i, &f) in xs.iter().enumerate().skip(head) {
        let prev_sum = ring[slot];
        let diff = if f.is_finite() && acc.is_finite() {
            acc += f;
            ring[slot] = acc;
            acc - prev_sum
        } else {
            if !f.is_nan() {
                acc += f;
            }
            ring[slot] = acc;
            num::float_op(Builtin::Subtract, acc, prev_sum)
        };
        slot += 1;
        if slot == width {
            slot = 0;
        }
        unsafe { out_ptr.add(i).write(diff); }
    }
    unsafe { out.set_len(len); }
    out
}

/// Single-pass, zero-null-mask L1 ring-buffer moving standard deviation on `&[f64]`.
/// Bit-for-bit identical to q's prefix-sum `mdev` definition while eliminating the
/// `Vec<bool>` null mask and both 80 MB intermediate prefix buffers.
fn mdev_float_ring(xs: &[f64], width: usize) -> Vec<f64> {
    let len = xs.len();
    let mut out: Vec<f64> = Vec::with_capacity(len);
    let out_ptr = out.as_mut_ptr();
    let mut ring_s = vec![0.0f64; width];
    let mut ring_sq = vec![0.0f64; width];
    let mut acc_s = 0.0f64;
    let mut acc_sq = 0.0f64;
    let mut active = 0i64;
    let head = width.min(len);
    for i in 0..head {
        let f = xs[i];
        if !f.is_nan() {
            acc_s += f;
            acc_sq += f * f;
            active += 1;
        }
        ring_s[i] = acc_s;
        ring_sq[i] = acc_sq;
        let es = num::float_op(Builtin::Multiply, 0.0, acc_s);
        let esq = num::float_op(Builtin::Multiply, 0.0, acc_sq);
        let ds = num::float_op(Builtin::Subtract, acc_s, es);
        let dsq = num::float_op(Builtin::Subtract, acc_sq, esq);
        let c = active as f64;
        let mean = ds / c;
        let val = num::canonical((dsq / c - mean * mean).sqrt());
        unsafe { out_ptr.add(i).write(val); }
    }
    let mut slot = 0usize;
    let mut denom = active as f64;
    for (i, &f) in xs.iter().enumerate().skip(head) {
        let old = xs[i - width];
        let prev_s = ring_s[slot];
        let prev_sq = ring_sq[slot];
        let val = if f.is_finite() && !old.is_nan() && acc_s.is_finite() && acc_sq.is_finite() {
            acc_s += f;
            acc_sq += f * f;
            ring_s[slot] = acc_s;
            ring_sq[slot] = acc_sq;
            let mean = (acc_s - prev_s) / denom;
            let sq_avg = (acc_sq - prev_sq) / denom;
            num::canonical((sq_avg - mean * mean).sqrt())
        } else {
            if !f.is_nan() {
                acc_s += f;
                acc_sq += f * f;
                active += 1;
            }
            if !old.is_nan() {
                active -= 1;
            }
            denom = active as f64;
            ring_s[slot] = acc_s;
            ring_sq[slot] = acc_sq;
            let ds = num::float_op(Builtin::Subtract, acc_s, prev_s);
            let dsq = num::float_op(Builtin::Subtract, acc_sq, prev_sq);
            let mean = ds / denom;
            num::canonical((dsq / denom - mean * mean).sqrt())
        };
        slot += 1;
        if slot == width {
            slot = 0;
        }
        unsafe { out_ptr.add(i).write(val); }
    }
    unsafe { out.set_len(len); }
    out
}

/// Parallel sliding-window moving sum on `&[i64]`. Wrapping integer arithmetic
/// is exact and associative, so parallel chunks are 100% bit-identical to the
/// prefix-sum definition with zero intermediate buffer.
fn msum_long_parallel(xs: &[i64], width: usize, threads: usize) -> Vec<i64> {
    let len = xs.len();
    let mut out: Vec<i64> = Vec::with_capacity(len);
    struct MutPtr(*mut i64);
    impl MutPtr {
        #[inline]
        fn ptr(&self) -> *mut i64 {
            self.0
        }
    }
    unsafe impl Send for MutPtr {}
    unsafe impl Sync for MutPtr {}
    let out_ptr = MutPtr(out.as_mut_ptr());

    let n_threads = if threads > 1 && len >= 131_072 {
        threads.min(len / 65_536).max(1)
    } else {
        1
    };
    let step = len.div_ceil(n_threads);
    crate::pool::for_each_task(n_threads, |tid| {
        let start = (tid * step).min(len);
        let end = (start + step).min(len);
        if start >= end {
            return;
        }
        let dst = out_ptr.ptr();
        let warm_start = start.saturating_sub(width);
        let mut running = 0i64;
        for &v in &xs[warm_start..start] {
            if v != i64::MIN {
                running = running.wrapping_add(v);
            }
        }
        let mut i = start;
        let head_end = width.min(end);
        while i < head_end {
            let v = xs[i];
            if v != i64::MIN {
                running = running.wrapping_add(v);
            }
            unsafe { dst.add(i).write(running); }
            i += 1;
        }
        while i < end {
            let add = xs[i];
            let sub = xs[i - width];
            let a = if add == i64::MIN { 0 } else { add };
            let b = if sub == i64::MIN { 0 } else { sub };
            running = running.wrapping_add(a).wrapping_sub(b);
            unsafe { dst.add(i).write(running); }
            i += 1;
        }
    });
    unsafe { out.set_len(len); }
    out
}

/// `n msum x` and the other moving-window functions.
pub(crate) fn moving(op: Builtin, x: &Value, y: &Value) -> Result<Value, QError> {
    let n = match x {
        Value::Float(_) | Value::Real(_) => return Err(type_err()),
        x => as_long(x).ok_or_else(type_err)?,
    };
    let column = match y {
        Value::Dict(d) => return dict(d.keys().clone(), moving(op, x, d.values())?),
        Value::Table(t) => return list::map_columns(t, |c| moving(op, x, c)),
        Value::List(items) => {
            let window = n.max(0) as usize;
            let out = (0..items.len()).map(|i| {
                let start = (i + 1).saturating_sub(window);
                let slice = &items[start..=i];
                match op {
                    Builtin::Msum => aggregate(Builtin::Sum, &Value::List(slice.to_vec().into())),
                    Builtin::Mavg => aggregate(Builtin::Avg, &Value::List(slice.to_vec().into())),
                    Builtin::Mmax => aggregate(Builtin::Max, &Value::List(slice.to_vec().into())),
                    Builtin::Mmin => aggregate(Builtin::Min, &Value::List(slice.to_vec().into())),
                    _ => Err(type_err()),
                }
            }).collect::<Result<Vec<_>, _>>()?;
            return Ok(Value::from_items(out));
        }
        Value::Vector(c) => c,
        _ => return Err(type_err()),
    };
    if op == Builtin::Mcount {
        let nulls = super::null_mask(column);
        let counts = window_counts(&nulls, n).map(|count| count as i32).collect();
        return Ok(Value::Vector(Column::Ints(counts)));
    }
    let s = simple(y)?;
    let t = s.t();
    let len = s.len();
    let window = |i: usize| -> std::ops::Range<usize> {
        if n <= 0 { i..i } else { (i + 1).saturating_sub(n as usize)..i + 1 }
    };
    Ok(Value::Vector(match op {
        Builtin::Msum => {
            if t == 1 || t == 10 {
                return Err(type_err());
            }
            let result = sum_type(t)?;
            if num::is_floaty(t) {
                if let Column::Floats(xs) = &s.col
                    && let Ok(width) = usize::try_from(n)
                    && (1..=4096).contains(&width)
                {
                    num::column_f(result, msum_float_ring(xs, width))
                } else {
                    num::column_f(result, window_sums(&s.col, n, |x| x)?)
                }
            } else if let Column::Longs(xs) = &s.col
                && let Ok(width) = usize::try_from(n)
                && width >= 1
                && width <= (len / 4).max(4096)
                && len >= 4096
            {
                let threads = crate::pool::query_threads(0);
                num::column_i(result, msum_long_parallel(xs, width, threads))
            } else {
                // Reuse the widening buffer for both prefix and result.
                let mut sums = num::ints(&s.col).ok_or_else(type_err)?;
                let mut running = 0i64;
                for v in &mut sums {
                    if *v != i64::MIN { running = running.wrapping_add(*v); }
                    *v = running;
                }
                for i in (0..len).rev() {
                    let w = window(i);
                    sums[i] = if w.is_empty() { 0 } else if w.start == 0 { sums[i] }
                        else { sums[i].wrapping_sub(sums[w.start - 1]) };
                }
                num::column_i(result, sums)
            }
        }
        Builtin::Mavg => {
            if let Column::Floats(xs) = &s.col
                && let Ok(width) = usize::try_from(n)
                && (1..=4096).contains(&width)
            {
                Column::Floats(mavg_float_ring(xs, width).into())
            } else {
                let nulls = super::null_mask(column);
                let counts = window_counts(&nulls, n);
                let mut sums = window_sums(&s.col, n, |x| x)?;
                // A null sum keeps its sign through the division, as in q.
                for (sum, count) in sums.iter_mut().zip(counts) {
                    if !sum.is_nan() {
                        *sum = num::canonical(*sum / count as f64);
                    }
                }
                Column::Floats(sums.into())
            }
        }
        Builtin::Mdev => {
            if let Column::Floats(xs) = &s.col
                && let Ok(width) = usize::try_from(n)
                && (1..=4096).contains(&width)
            {
                Column::Floats(mdev_float_ring(xs, width).into())
            } else {
                let nulls = super::null_mask(column);
                let counts = window_counts(&nulls, n);
                let mut sums = window_sums(&s.col, n, |x| x)?;
                let squares = window_sums(&s.col, n, |x| x * x)?;
                for ((sum, square), count) in sums.iter_mut().zip(squares).zip(counts) {
                    let c = count as f64;
                    let mean = *sum / c;
                    *sum = num::canonical((square / c - mean * mean).sqrt());
                }
                Column::Floats(sums.into())
            }
        }
        Builtin::Mmax | Builtin::Mmin => {
            column_extreme(&s, usize::try_from(n).unwrap_or(0), op == Builtin::Mmax)?
        }
        _ => return Err(type_err()),
    }))
}

/// Positions of a window's candidates for its extreme, oldest first: each
/// is better than every later one, so the front is the window's extreme.
/// Every item enters and leaves once, so the pass is linear in the rows.
fn window_extremes<T: Copy + PartialOrd>(
    values: &[T],
    width: usize,
    identity: T,
    skip: impl Fn(T) -> bool,
    greatest: bool,
) -> Vec<T> {
    if greatest {
        extremes_by(values, width, identity, skip, |a, b| a > b)
    } else {
        extremes_by(values, width, identity, skip, |a, b| a < b)
    }
}

fn extremes_by<T: Copy>(
    values: &[T],
    width: usize,
    identity: T,
    skip: impl Fn(T) -> bool,
    better: impl Fn(T, T) -> bool,
) -> Vec<T> {
    if width == 0 {
        return vec![identity; values.len()];
    }
    if width >= values.len() {
        /*
         * No candidate expires. Each strict improvement ends a run of
         * identical answers, including the first sign of equal zeros.
         */
        let mut best = identity;
        let mut out = Vec::with_capacity(values.len());
        for (i, &value) in values.iter().enumerate() {
            if !skip(value) && better(value, best) {
                out.resize(i, best);
                best = value;
            }
        }
        out.resize(values.len(), best);
        return out;
    }
    let mut candidates: std::collections::VecDeque<usize> =
        std::collections::VecDeque::with_capacity(width);
    let mut out = Vec::with_capacity(values.len());
    /*
     * Batch result writes separately from deque updates. This limits
     * interleaved writes to the two large allocations and costs at most
     * 512 bytes on the stack for the supported column types.
     */
    let mut buffer = [identity; 64];
    for (i, &value) in values.iter().enumerate() {
        // Expire before pushing to avoid growing a full window of ties.
        if candidates.front().is_some_and(|&j| i - j >= width) {
            candidates.pop_front();
        }
        if !skip(value) {
            /*
             * Drop candidates the new item strictly beats; an equal earlier
             * item stays ahead of it, as the reducer keeps the first.
             */
            while candidates.back().is_some_and(|&j| better(value, values[j])) {
                candidates.pop_back();
            }
            candidates.push_back(i);
        }
        let slot = i % buffer.len();
        buffer[slot] = candidates.front().map_or(identity, |&j| values[j]);
        if slot == buffer.len() - 1 {
            out.extend_from_slice(&buffer);
        }
    }
    out.extend_from_slice(&buffer[..values.len() % buffer.len()]);
    out
}

/// Select each window's extreme in the storage type. A window spanning
/// the column gives prefix extrema. Empty windows use the typed identity.
fn column_extreme(s: &Simple, width: usize, greatest: bool) -> Result<Column, QError> {
    let identity = extreme(s.t(), greatest)?;
    // The result always takes either a stored item or the typed identity.
    macro_rules! apply {
        ($($column:ident $atom:ident => $skip:expr),* $(,)?) => {
            match (&s.col, identity) {
                $((Column::$column(v), Value::$atom(empty)) => Ok(Column::$column(
                    window_extremes(v, width, empty, $skip, greatest).into()
                )),)*
                _ => Err(type_err()),
            }
        };
    }
    let int_null = |v| v == i32::MIN;
    let long_null = |v| v == i64::MIN;
    apply! {
        Bools Bool => |_| false,
        Bytes Byte => |_| false,
        Chars Char => |_| false,
        Shorts Short => |v| v == i16::MIN,
        Ints Int => int_null,
        Longs Long => long_null,
        Reals Real => f32::is_nan,
        Floats Float => f64::is_nan,
        Timestamps Timestamp => long_null,
        Months Month => int_null,
        Dates Date => int_null,
        Datetimes Datetime => f64::is_nan,
        Timespans Timespan => long_null,
        Minutes Minute => int_null,
        Seconds Second => int_null,
        Times Time => int_null,
    }
}

/// `a ema x`: exponential moving average with smoothing `a`.
pub(crate) fn ema(x: &Value, y: &Value) -> Result<Value, QError> {
    let Value::Vector(c) = y else { return Err(type_err()) };
    if matches!(c, Column::Reals(_)) {
        return Err(rank_err());
    }
    let a = simple(x)?;
    let alphas = num::floats(&a.col).ok_or_else(type_err)?;
    let v = num::floats(c).ok_or_else(type_err)?;
    if !a.atom && alphas.len() != v.len() {
        return Err(length());
    }
    let mut out = Vec::with_capacity(v.len());
    for (i, &f) in v.iter().enumerate() {
        let alpha = num::at(&alphas, a.atom, i);
        out.push(if i == 0 { f } else { num::canonical(alpha * f + (1.0 - alpha) * out[i - 1]) });
    }
    Ok(Value::Vector(Column::Floats(out.into())))
}

#[test]
fn numeric_truth_matches_widening_for_empty_and_exceptional_inputs() {
    let check = |col: Column| {
        let truth: Vec<_> = if num::is_floaty(col.type_code()) {
            num::floats(&col)
                .unwrap()
                .into_iter()
                .map(|x| x != 0.0)
                .collect()
        } else {
            num::ints(&col)
                .unwrap()
                .into_iter()
                .map(|x| x != 0)
                .collect()
        };
        let v = Value::Vector(col);
        assert_eq!(
            aggregate(Builtin::Any, &v).unwrap(),
            Value::Bool(truth.contains(&true))
        );
        assert_eq!(
            aggregate(Builtin::All, &v).unwrap(),
            Value::Bool(!truth.contains(&false))
        );
    };
    for t in [1, 4, 5, 6, 10, 12, 13, 14, 16, 17, 18, 19] {
        let data = [0, i64::MIN, i64::MAX, i64::MIN + 1, -1, 32, 0];
        for i in 0..=data.len() {
            for j in i..=data.len() {
                check(num::column_i(t, data[i..j].to_vec()));
            }
        }
    }
    for t in [8, 9, 15] {
        let data = [-0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.0, 0.0];
        for i in 0..=data.len() {
            for j in i..=data.len() {
                check(num::column_f(t, data[i..j].to_vec()));
            }
        }
    }
    for c in [
        Column::Guids(Default::default()),
        Column::Symbols(Default::default()),
    ] {
        for op in [Builtin::Any, Builtin::All] {
            assert_eq!(
                aggregate(op, &Value::Vector(c.clone())).unwrap_err().kind(),
                crate::ErrorKind::Type
            );
        }
    }
}

#[test]
fn long_truth_matches_numeric_conversion() {
    let alphabet = [0, 1, -1, i64::MIN, i64::MAX, i64::MIN + 1];
    for len in 0..=4 {
        for mut bits in 0..alphabet.len().pow(len) {
            let xs = (0..len).map(|_| {
                let item = alphabet[bits % alphabet.len()];
                bits /= alphabet.len();
                item
            }).collect();
            let col = Column::Longs(xs);
            let reference = num::ints(&col).unwrap();
            let input = Value::Vector(col);
            assert_eq!(aggregate(Builtin::Any, &input).unwrap(), Value::Bool(reference.iter().any(|&x| x != 0)));
            assert_eq!(aggregate(Builtin::All, &input).unwrap(), Value::Bool(reference.iter().all(|&x| x != 0)));
        }
    }
}

#[test]
fn ratios_use_the_previous_input_across_blocks() {
    let mut random = fastrand::Rng::with_seed(1201);
    for t in [1, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        for n in [0, 1, 3, 127, 128, 129, 256, 511] {
            let column = if num::is_floaty(t) {
                let mut values = vec![
                    -0.0,
                    -f64::NAN,
                    1.0,
                    0.0,
                    -2.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ];
                values.resize_with(n, || f64::from_bits(random.u64(..)));
                num::column_f(t, values)
            } else {
                let mut values = vec![i64::MIN, 0, i64::MAX, 1, -3, i64::MIN + 1, 2];
                values.resize_with(n, || random.i64(..));
                num::column_i(t, values)
            };
            let input = num::floats(&column).unwrap();
            let mut expected = input.clone();
            for i in 1..n {
                expected[i] = input[i] / input[i - 1];
            }
            let actual = running(Builtin::Ratios, &Value::Vector(column)).unwrap();
            assert!(
                actual.identical(&Value::Vector(num::column_f(9, expected))),
                "type {t}, count {n}"
            );
        }
    }
}

#[test]
fn running_means_match_the_widened_prefix_at_every_row() {
    fn check(input: Column) {
        let widened = num::floats(&input).unwrap();
        let result = running(Builtin::Avgs, &Value::Vector(input)).unwrap();
        let Value::Vector(Column::Floats(values)) = result else {
            panic!("expected a Float vector")
        };
        assert_eq!(values.len(), widened.len());
        let (mut sum, mut count) = (0.0, 0usize);
        for (i, x) in widened.into_iter().enumerate() {
            if !x.is_nan() {
                sum += x;
                count += 1;
            }
            let mean = if count == 0 {
                f64::NAN
            } else {
                sum / count as f64
            };
            assert_eq!(values[i].to_bits(), mean.to_bits(), "row {i}");
        }
    }

    let mut rng = fastrand::Rng::with_seed(781);
    for n in [
        0, 1, 2, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257, 511, 1025,
    ] {
        for t in [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19] {
            let mut xs = vec![i64::MIN, i64::MAX, i64::MIN + 1, 0, 1, -1];
            xs.resize_with(n, || rng.i64(..));
            check(num::column_i(t, xs));
        }
        for t in [8, 9, 15] {
            let mut xs: Vec<_> = (0..n).map(|_| f64::from_bits(rng.u64(..))).collect();
            check(num::column_f(t, xs.clone()));
            xs.iter_mut().take(129).for_each(|v| *v = -f64::NAN);
            check(num::column_f(t, xs));
        }
    }
    for start in [0, 1, 126, 127, 128, 129, 255] {
        let mut xs = vec![-0.0; start];
        xs.extend([1e20, 1.0, -1e20, 3.0, f64::MAX, f64::MAX, f64::NEG_INFINITY]);
        xs.extend([f64::NAN; 256]);
        xs.extend([4.0; 129]);
        check(Column::Floats(xs.into()));
    }
    for n in [127, 128, 129, 256, 513] {
        let mut xs = vec![f64::NAN; n];
        xs.extend([2.0, 3.0, -7.0]);
        xs.extend([f64::NAN; 384]);
        xs.extend([5.0, f64::INFINITY]);
        xs.extend([-f64::NAN; 384]);
        xs.push(f64::NEG_INFINITY);
        xs.extend([f64::NAN; 384]);
        check(Column::Floats(xs.into()));
    }
    for c in [
        Column::Guids(Default::default()),
        Column::Symbols(Default::default()),
    ] {
        assert_eq!(running(Builtin::Avgs, &Value::Vector(c)), Err(type_err()));
    }
}

#[test]
fn running_sums_keep_wide_prefixes_and_skip_input_nulls() {
    let mut random = fastrand::Rng::with_seed(987);
    for t in [1, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15, 16, 17, 18, 19] {
        let result = sum_type(t).unwrap();
        for n in [0, 1, 7, 127, 256, 511] {
            let (column, expected) = if num::is_floaty(t) {
                let mut values = vec![
                    -0.0,
                    -f64::NAN,
                    1e20,
                    1.0,
                    -1e20,
                    0.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    2.0,
                ];
                values.resize_with(n, || f64::from_bits(random.u64(..)));
                let column = num::column_f(t, values);
                let mut acc = 0.0;
                let out = num::floats(&column)
                    .unwrap()
                    .iter()
                    .map(|&x| {
                        if !x.is_nan() {
                            acc += x;
                        }
                        acc
                    })
                    .collect();
                (column, num::column_f(result, out))
            } else {
                let mut values = vec![i64::MIN, 0, i64::MAX, 1, -3, i64::MIN + 1, 2];
                values.resize_with(n, || random.i64(..));
                let column = num::column_i(t, values);
                let mut acc = 0i64;
                let out = num::ints(&column)
                    .unwrap()
                    .iter()
                    .map(|&x| {
                        if x != i64::MIN {
                            acc = acc.wrapping_add(x);
                        }
                        acc
                    })
                    .collect();
                (column, num::column_i(result, out))
            };
            let actual = running(Builtin::Sums, &Value::Vector(column)).unwrap();
            assert!(
                actual.identical(&Value::Vector(expected)),
                "type {t}, count {n}"
            );
        }
    }
}

#[test]
fn deltas_match_subtraction_from_the_shifted_column() {
    let mut random = fastrand::Rng::with_seed(81508);
    for t in [1, 4, 5, 6, 7, 8, 9, 12, 13, 14, 15, 16, 17, 18, 19] {
        for n in [1, 2, 9, 128, 259] {
            let column = if num::is_floaty(t) {
                let mut values = vec![
                    -0.0,
                    0.0,
                    f64::NAN,
                    1.0,
                    f64::NEG_INFINITY,
                    f64::INFINITY,
                    f64::INFINITY,
                    -f64::NAN,
                    f64::from_bits(1),
                ];
                values.resize_with(n, || f64::from_bits(random.u64(..)));
                match t {
                    8 => Column::Reals(values.into_iter().map(|x| x as f32).collect()),
                    9 => Column::Floats(values.into()),
                    _ => Column::Datetimes(values.into()),
                }
            } else {
                let mut values = vec![i64::MAX, -1, i64::MIN + 1, 1, i64::MIN, 0, 1];
                values.resize_with(n, || random.i64(..));
                num::column_i(t, values)
            };
            let input = Value::Vector(column.with_attr(crate::Attr::Grouped));
            let Value::Vector(mut before) = list::shift(&input, 1).unwrap() else {
                panic!()
            };
            assert!(before.set(0, &num::atom_i(t, 0)));
            let expected = dyad(Builtin::Subtract, &input, &Value::Vector(before)).unwrap();
            let got = running(Builtin::Deltas, &input).unwrap();
            assert!(got.identical(&expected), "type {t}, count {n}");
            assert_eq!(super::attr_of(&input), crate::Attr::Grouped);
        }
    }
}

#[test]
fn long_differ_matches_adjacent_q_values_including_repeated_nulls() {
    let mut rng = fastrand::Rng::with_seed(11673);
    let edge = [i64::MIN, i64::MIN, i64::MIN + 1, i64::MAX, 0, 1, -1];
    for n in [0, 1, 2, 3, 63, 64, 65, 4097] {
        let xs = (0..n).map(|i| {
            if i < edge.len() { edge[i] } else { edge[rng.usize(..edge.len())] }
        }).collect();
        let x = Value::Vector(Column::Longs(xs).with_attr(crate::Attr::Grouped));
        let atoms = items(&x).unwrap();
        let expected = (0..n)
            .map(|i| i == 0 || !matches(&atoms[i - 1], &atoms[i]))
            .collect();
        let result = running(Builtin::Differ, &x).unwrap();
        assert!(result.identical(&Value::Vector(Column::Bools(expected))));
        assert_eq!(super::attr_of(&x), crate::Attr::Grouped);
    }
    assert_eq!(running(Builtin::Differ, &Value::Long(42)).unwrap(), Value::Bool(false));
}

#[test]
fn typed_differ_matches_adjacent_q_values_without_resolving_ordinals() {
    use crate::{Attr, Domain, Sym};

    fn check(x: Value) {
        let atoms = items(&x).unwrap();
        let expected = (0..atoms.len())
            .map(|i| i == 0 || !matches(&atoms[i], &atoms[i - 1]))
            .collect();
        let result = running(Builtin::Differ, &x).unwrap();
        assert!(result.identical(&Value::Vector(Column::Bools(expected))));
    }

    let mut random = fastrand::Rng::with_seed(6905);
    for n in [0, 1, 2, 7, 64, 259] {
        let edges = [i64::MIN, i64::MIN + 1, i64::MAX, 0, 1, 2];
        let ints: Vec<_> = (0..n).map(|_| edges[random.usize(..edges.len())]).collect();
        for t in [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19] {
            let col = num::column_i(t, ints.clone()).with_attr(Attr::Grouped);
            check(Value::Vector(col));
        }
        let values = [
            f64::NAN,
            -f64::NAN,
            0.0,
            -0.0,
            1.0,
            1.0 + f64::EPSILON,
            1.0 + 1e-8,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for t in [8, 9, 15] {
            let floats = values.into_iter().cycle().take(n).collect();
            check(Value::Vector(num::column_f(t, floats)));
        }
    }
    let a = Sym::from_bytes(b"\xff");
    let b = Sym::from_bytes(b"\xfe");
    check(Value::Vector(Column::Symbols(vec![a, a, b, b, a].into())));
    check(Value::Vector(Column::Guids(
        vec![[0; 16], [1; 16], [1; 16]].into(),
    )));
    let domain = Domain::symbols("sym".into(), vec![a, a]);
    check(Value::Vector(Column::Enums(
        domain.into(),
        vec![0, 1, 1, 2, 3, i32::MIN, i32::MIN].into(),
    )));
    check(Value::List(
        vec![
            Value::Float(1.0),
            Value::Float(1.0 + f64::EPSILON),
            Value::Int(1),
            Value::Long(1),
        ]
        .into(),
    ));
}

#[test]
fn integer_reductions_match_widening_null_elision_and_wrapping() {
    let mut rng = fastrand::Rng::with_seed(0x3754);
    for t in [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19] {
        let limits = [i64::MIN, i64::MIN + 1, i64::MAX, 1, -1, 0];
        for n in [0, 1, 2, 6, 7, 8, 9, 127, 256, 257] {
            let mut input = limits[..n.min(limits.len())].to_vec();
            input.resize_with(n, || rng.i64(..));
            let col = num::column_i(t, input);
            let wide = num::ints(&col).unwrap();
            let xs = wide.iter().copied().filter(|&x| x != i64::MIN);
            let value = Value::Vector(col);
            let expected = [
                (
                    Builtin::Sum,
                    xs.clone().fold(0, i64::wrapping_add),
                    sum_type(t).unwrap(),
                ),
                (
                    Builtin::Prd,
                    xs.clone().fold(1, i64::wrapping_mul),
                    if t == 7 { 7 } else { 6 },
                ),
            ];
            for (op, x, out) in expected {
                let result = aggregate(op, &value);
                if op == Builtin::Prd && !num::is_num(t) {
                    assert_eq!(result, Err(type_err()));
                } else {
                    assert_eq!(result.unwrap(), num::column_i(out, vec![x]).item(0));
                }
            }
            for (op, best) in [(Builtin::Min, xs.clone().min()), (Builtin::Max, xs.max())] {
                let want = best.map_or_else(
                    || extreme(t, op == Builtin::Max).unwrap(),
                    |x| num::column_i(t, vec![x]).item(0),
                );
                assert_eq!(aggregate(op, &value).unwrap(), want, "{op:?} {t} {n}");
            }
        }
    }
}

#[test]
fn paired_reductions_follow_the_compacted_lane_order() {
    let check = |x: Column, y: Column| {
        let a = num::floats(&x).unwrap();
        let b = num::floats(&y).unwrap();
        let pairs = a
            .into_iter()
            .zip(b)
            .filter(|(p, q)| !p.is_nan() && !q.is_nan())
            .collect::<Vec<_>>();
        let sum = |term: fn(f64, f64) -> f64| {
            let mut lanes = [0.0; 8];
            for (i, &(p, q)) in pairs.iter().enumerate() {
                lanes[i % 8] += term(p, q);
            }
            lanes.into_iter().fold(0.0, |a, b| a + b)
        };
        let n = pairs.len() as f64;
        let sx = sum(|x, _| x);
        let sy = sum(|_, y| y);
        let sxy = sum(|x, y| x * y);
        let sxx = sum(|x, _| x * x);
        let syy = sum(|_, y| y * y);
        let cov = float_sum(pairs.iter().map(|(x, y)| (x - sx / n) * (y - sy / n))) / n;
        let cor = (sxy - sx * sy / n) / ((sxx - sx * sx / n) * (syy - sy * sy / n)).sqrt();
        let (x, y) = (Value::Vector(x), Value::Vector(y));
        for (op, expected) in [
            (Builtin::Wsum, sxy),
            (Builtin::Wavg, sxy / sx),
            (Builtin::Cov, cov),
            (Builtin::Scov, cov * n / (n - 1.0)),
            (Builtin::Cor, cor),
        ] {
            let Value::Float(got) = pairwise(op, &x, &y).unwrap() else {
                panic!("expected float")
            };
            assert_eq!(
                got.to_bits(),
                num::canonical(expected).to_bits(),
                "{op:?} on {pairs:?}"
            );
        }
    };
    let mut rng = fastrand::Rng::with_seed(0x3012);
    for n in [0, 1, 2, 7, 8, 9, 15, 16, 17, 127, 1025] {
        for _ in 0..16 {
            let mut sample = || {
                Column::Floats(
                    (0..n)
                        .map(|_| match rng.u8(0..10) {
                            0 => f64::from_bits(0xfff8_0000_1234_5678),
                            1 => -0.0,
                            2 => 1e16,
                            3 => -1e16,
                            _ => rng.f64() - 0.5,
                        })
                        .collect(),
                )
            };
            let (x, y) = (sample(), sample());
            let ints = [i64::MAX, 0, i64::MIN + 1, 1, i64::MIN, -9];
            let z = Column::Longs(ints.into_iter().cycle().take(n).collect());
            check(x.clone(), y.clone());
            check(z.clone(), x);
            check(y, z.clone());
            check(z.clone(), z);
        }
    }
    check(
        Column::Floats(vec![0.0, 1.0].into()),
        Column::Floats(vec![f64::INFINITY, 2.0].into()),
    );
}

#[test]
fn cumulative_extremes_close_runs_at_strict_improvements() {
    let input = [
        f64::NAN,
        3.0,
        2.0,
        2.0,
        -0.0,
        0.0,
        f64::NAN,
        -1.0,
        -2.0,
        f64::NEG_INFINITY,
    ];
    let expected = [
        f64::INFINITY,
        3.0,
        2.0,
        2.0,
        -0.0,
        -0.0,
        -0.0,
        -1.0,
        -2.0,
        f64::NEG_INFINITY,
    ];
    for greatest in [false, true] {
        let sign = |x: f64| if greatest { -x } else { x };
        let values = input.map(sign);
        for width in [values.len(), usize::MAX] {
            let actual =
                window_extremes(&values, width, sign(f64::INFINITY), f64::is_nan, greatest);
            assert_eq!(
                actual.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                expected.map(|x| sign(x).to_bits())
            );
        }
    }
}

#[test]
fn moving_extremes_keep_first_zero_and_empty_windows_across_batches() {
    let samples = [
        (0, 3.0),
        (62, -0.0),
        (63, 0.0),
        (64, 0.0),
        (128, -0.0),
        (4160, 2.0),
        (4226, -1.0),
    ];
    for len in [63, 64, 65, 127, 128, 129, 4227] {
        let mut values = vec![f64::NAN; len];
        for (i, value) in samples {
            if i < len {
                values[i] = value;
            }
        }
        for width in [1, 7, 64, 65, 4096, 4097] {
            for greatest in [false, true] {
                let empty = if greatest {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                };
                let actual = window_extremes(&values, width, empty, f64::is_nan, greatest);
                assert_eq!(actual.len(), len);
                for (i, x) in actual.iter().enumerate() {
                    let mut expected = empty;
                    for (j, value) in samples {
                        if j <= i && i - j < width {
                            let better = if greatest {
                                value > expected
                            } else {
                                value < expected
                            };
                            if better {
                                expected = value;
                            }
                        }
                    }
                    assert_eq!(
                        x.to_bits(),
                        expected.to_bits(),
                        "{len} {width} {greatest} {i}"
                    );
                }
            }
        }
    }
}

#[test]
fn typed_moving_extremes_keep_nulls_identities_and_temporal_tags() {
    let mut random = fastrand::Rng::with_seed(849);
    for t in [1, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let raw: Vec<_> = (0..259)
            .map(|i| match i % 17 {
                0..=2 => i64::MIN,
                3 => i64::MIN + 1,
                4 => i64::MAX,
                5 => 32,
                _ => random.i64(-50..50),
            })
            .collect();
        let column = if num::is_floaty(t) {
            let values = raw
                .into_iter()
                .map(|n| num::as_float(n, i64::MIN, i64::MAX));
            num::column_f(t, values.collect())
        } else {
            num::column_i(t, raw)
        };
        let input = Value::Vector(column.clone());
        for width in [0, 1, 2, 8, 259, 260] {
            for (op, reduce) in [(Builtin::Mmin, Builtin::Min), (Builtin::Mmax, Builtin::Max)] {
                let result = moving(op, &Value::Long(width), &input).unwrap();
                if width == column.len() as i64 && !num::is_floaty(t) {
                    let scan = if op == Builtin::Mmax {
                        Builtin::Maxs
                    } else {
                        Builtin::Mins
                    };
                    let prefix = running(scan, &input).unwrap();
                    assert!(prefix.identical(&result), "{t} {scan:?}");
                }
                let Value::Vector(values) = result else {
                    panic!()
                };
                assert_eq!(values.type_code(), t);
                assert_eq!(values.len(), column.len());
                for (i, end) in (1..=values.len()).enumerate() {
                    let rows = (end.saturating_sub(width as usize)..end).collect::<Vec<_>>();
                    let part = Value::Vector(column.select_rows(&rows));
                    let expected = aggregate(reduce, &part).unwrap();
                    assert_eq!(values.item(i), expected, "{t} {op:?} {width} {i}");
                }
            }
        }
    }
}

#[test]
fn moving_floats_keep_prefix_rounding_and_nan_signs() {
    use Builtin::{Mavg, Mdev, Msum};
    let mut random = fastrand::Rng::with_seed(537);
    for n in [0, 1, 127, 128, 129, 511] {
        let mut input: Vec<_> = (0..n).map(|_| random.f64() - 0.5).collect();
        for mode in 0..4 {
            if mode != 0 {
                let edge: &[f64] = match mode {
                    1 => &[-0.0, f64::NAN, -f64::NAN],
                    2 => &[1e20, 1.0, -1e20, 3.0, 1e-300],
                    _ => &[f64::INFINITY, 0.0, 1.0, f64::NEG_INFINITY],
                };
                for (value, &x) in input.iter_mut().step_by(5).zip(edge.iter().cycle()) {
                    *value = x;
                }
            }
            let y = Value::Vector(Column::Floats(input.clone().into()));
            let prefix = |square: bool| {
                let mut sum = 0.0;
                input
                    .iter()
                    .map(|&x| {
                        if !x.is_nan() {
                            sum += if square { x * x } else { x };
                        }
                        sum
                    })
                    .collect::<Vec<_>>()
            };
            let totals = prefix(false);
            let squares = prefix(true);
            for width in [-2, 0, 1, 3, 127, 128, 129, 512, i64::MAX] {
                let w = usize::try_from(width).unwrap_or(0);
                let differences = |prefix: &[f64]| -> Vec<f64> {
                    (0..n)
                        .map(|i| {
                            let old = if i < w { 0.0 * prefix[i] } else { prefix[i - w] };
                            num::float_op(Builtin::Subtract, prefix[i], old)
                        })
                        .collect()
                };
                let sums = differences(&totals);
                let sq = differences(&squares);
                let counts: Vec<i64> = (0..n)
                    .map(|i| {
                        input[(i + 1).saturating_sub(w)..i + 1]
                            .iter()
                            .filter(|f| !f.is_nan())
                            .count() as i64
                    })
                    .collect();
                /*
                 * Keep the reference deviation as a separate float pass over
                 * complete windows. Inspecting sqrt directly as bits can give a
                 * different NaN sign from the original optimized vector result.
                 */
                let deviations: Vec<f64> = (0..n)
                    .map(|i| {
                        let count = counts[i] as f64;
                        let mean = sums[i] / count;
                        num::canonical((sq[i] / count - mean * mean).sqrt())
                    })
                    .collect();
                for op in [Msum, Mavg, Mdev] {
                    let result = moving(op, &Value::Long(width), &y).unwrap();
                    let Value::Vector(Column::Floats(values)) = result else {
                        panic!()
                    };
                    assert_eq!(values.len(), n);
                    for (i, &value) in values.iter().enumerate() {
                        let sum = sums[i];
                        let expected = match op {
                            Msum => num::canonical(sum),
                            Mavg if sum.is_nan() => sum,
                            Mavg => num::canonical(sum / counts[i] as f64),
                            Mdev => deviations[i],
                            _ => unreachable!(),
                        };
                        assert_eq!(
                            value.to_bits(),
                            expected.to_bits(),
                            "{op:?} {width} {n} {mode} {i}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn sparse_means_keep_both_words_and_the_last_odd_word_in_order() {
    let mut rng = fastrand::Rng::with_seed(83015);
    for len in [
        31, 32, 33, 63, 64, 65, 95, 96, 97, 192, 193, 511, 512, 513, 8191, 8192, 8193,
    ] {
        for start in 0..64 {
            let mut xs = vec![f64::from_bits(0xfff8_0000_0000_0100); len];
            for (i, x) in xs.iter_mut().enumerate() {
                // Include full and empty pairs after a sparse first word.
                let present = match i / 64 % 8 {
                    1 => true,
                    2 => false,
                    _ => i % 64 == start || [1, 31, 32, 63].contains(&(i % 64)),
                };
                if present {
                    *x = rng.i64(..) as f64;
                }
            }
            let mut expected = [0.0; 8];
            let mut count = 0;
            for &x in &xs {
                if !x.is_nan() {
                    expected[count % 8] += x;
                    count += 1;
                }
            }
            let values = Column::Floats(xs.into());
            let sums = FloatSums::from_column(&values).unwrap();
            assert_eq!(sums.count, count);
            assert_eq!(
                sums.lanes[0].map(f64::to_bits),
                expected.map(f64::to_bits),
                "{len} {start}"
            );
        }
    }
}

#[test]
fn sparse_integer_pairs_keep_lane_numbers_and_convert_infinities() {
    let mut rng = fastrand::Rng::with_seed(70285);
    for len in [64, 65, 95, 96, 97, 511, 512, 8193] {
        for pos in 0..64 {
            let mut values = vec![i64::MIN; len];
            for i in (5..len).step_by(61) {
                values[i] = rng.i64(-30_000..30_000);
            }
            for probe in [i64::MAX, -i64::MAX, 123] {
                values[pos] = probe;
                let mut expected = [0.0; 8];
                let mut n = 0;
                for &x in &values {
                    if x != i64::MIN {
                        expected[n % 8] += match x {
                            i64::MAX => f64::INFINITY,
                            x if x == -i64::MAX => f64::NEG_INFINITY,
                            _ => x as f64,
                        };
                        n += 1;
                    }
                }
                for t in [5, 6, 7] {
                    let column = num::column_i(t, values.clone());
                    let sums = FloatSums::from_column(&column).unwrap();
                    assert_eq!(sums.count, n);
                    assert_eq!(
                        sums.lanes[0].map(f64::to_bits),
                        expected.map(f64::to_bits),
                        "{t} {len} {pos} {probe}"
                    );
                }
            }
        }
    }
}

#[test]
fn density_sampling_distinguishes_a_short_prefix_from_scattered_gaps() {
    let mut values = vec![[0_i64; 32]; 256];
    let gap = |x| x == i64::MIN;
    let use_packing = |words: &[[i64; 32]]| scattered_nulls::<_, true>(words, &gap);
    for word in &mut values {
        for i in (0..32).step_by(4) {
            word[i] = i64::MIN;
        }
    }
    assert!(use_packing(&values));
    assert!(!use_packing(&values[..7]));
    assert!(use_packing(&values[..8]));
    values[8..].fill([i64::MIN; 32]);
    assert!(!use_packing(&values));
    values[8..].fill([0; 32]);
    assert!(!use_packing(&values));
    values.reverse();
    assert!(!use_packing(&values));
}

#[test]
fn scattered_nulls_preserve_each_lane_across_batches() {
    let mut rng = fastrand::Rng::with_seed(7051);
    for n in [
        255, 256, 257, 359, 360, 361, 511, 512, 513, 2049, 4097, 8449, 16777,
    ] {
        for step in [3, 5, 7, 13, 31] {
            for prefix in [0, 8, 40] {
                let xs: Vec<_> = (0..n)
                    .map(|i| {
                        if i >= prefix && (i - prefix) % step == 0 {
                            i64::MIN
                        } else {
                            rng.i64(..)
                        }
                    })
                    .collect();
                let mut special = xs.clone();
                special[239] = i64::MAX;
                special[248] = -i64::MAX;
                let floats = xs
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| match v {
                        i64::MIN => f64::from_bits(0x7ff8_0000_0000_0091),
                        _ if i % 13 == 0 => -0.0,
                        _ if i % 7 == 0 => f64::from_bits(1),
                        _ => v as f64,
                    })
                    .collect();
                for col in [
                    num::column_i(5, xs.clone()),
                    num::column_i(6, xs.clone()),
                    num::column_i(5, special.clone()),
                    num::column_i(6, special.clone()),
                    Column::Longs(xs.into()),
                    Column::Longs(special.into()),
                    Column::Floats(floats),
                ] {
                    let widened = num::floats(&col).unwrap();
                    for center in [None, Some(1.25)] {
                        if center.is_some() && widened.iter().any(|v| v.is_infinite()) {
                            continue;
                        }
                        let mut expected = [0.0; 8];
                        let mut count = 0;
                        for &x in &widened {
                            if x.is_nan() {
                                continue;
                            }
                            expected[count % 8] += match center {
                                None => x,
                                Some(mean) => (x - mean) * (x - mean),
                            };
                            count += 1;
                        }
                        let sums = match center {
                            None => FloatSums::from_column(&col),
                            Some(mean) => FloatSums::mapped(
                                &col,
                                MomentPass::Centered { dense: false },
                                |x| (x - mean) * (x - mean),
                            ),
                        }
                        .unwrap();
                        assert_eq!(sums.count, count);
                        assert_eq!(
                            sums.lanes[0].map(f64::to_bits),
                            expected.map(f64::to_bits),
                            "{} {n} {step} {prefix} {center:?}",
                            col.type_code()
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn typed_moments_match_materialized_doubles_across_block_boundaries() {
    let mut random = fastrand::Rng::with_seed(308);
    for n in [0, 1, 7, 8, 9, 127, 128, 129, 255, 256, 257, 513, 3197] {
        for mode in 0..5 {
            let xs: Vec<_> = (0..n)
                .map(|i| match mode {
                    0 => i64::MIN,
                    1 => {
                        if i == 2 {
                            i64::MIN
                        } else {
                            i as i64
                        }
                    }
                    2 => [i64::MAX, 1, i64::MIN, -9, -i64::MAX][i % 5],
                    3 if random.bool() => i64::MIN,
                    _ => random.i64(..),
                })
                .collect();
            let mut columns: Vec<_> = [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19]
                .into_iter()
                .map(|t| num::column_i(t, xs.clone()))
                .collect();
            let edge = [
                f32::NAN,
                -0.0,
                0.0,
                1.0,
                -1.0,
                1e20,
                -1e20,
                f32::INFINITY,
                f32::NEG_INFINITY,
            ];
            let reals: Vec<_> = (0..n)
                .map(|_| edge[random.usize(..if mode < 3 { 7 } else { 9 })])
                .collect();
            columns.push(Column::Reals(reals.into()));
            for col in columns {
                let tag = col.type_code();
                let widened = Value::Vector(Column::Floats(num::floats(&col).unwrap().into()));
                let input = Value::Vector(col);
                for op in [
                    Builtin::Avg,
                    Builtin::Var,
                    Builtin::Dev,
                    Builtin::Svar,
                    Builtin::Sdev,
                ] {
                    let Value::Float(expected) = aggregate(op, &widened).unwrap() else {
                        panic!()
                    };
                    let Value::Float(actual) = aggregate(op, &input).unwrap() else {
                        panic!()
                    };
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "{tag} {n} {mode} {op:?}"
                    );
                }
                if tag == 8 {
                    for op in [Builtin::Sum, Builtin::Prd, Builtin::Min, Builtin::Max] {
                        let Value::Float(expected) = aggregate(op, &widened).unwrap() else {
                            panic!()
                        };
                        let Value::Real(actual) = aggregate(op, &input).unwrap() else {
                            panic!()
                        };
                        let Value::Real(narrowed) = num::atom_f(tag, expected) else {
                            panic!()
                        };
                        assert_eq!(actual.to_bits(), narrowed.to_bits(), "{n} {mode} {op:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn float_variance_matches_materialized_lane_order_bit_for_bit() {
    fn sum(values: &[f64]) -> f64 {
        let mut lanes = [0.0; 8];
        for (i, &v) in values.iter().enumerate() { lanes[i % 8] += v; }
        lanes.into_iter().fold(0.0, |a, b| a + b)
    }
    let check = |xs: &[f64]| {
        let v = Value::Vector(Column::Floats(xs.to_vec().into()));
        let valid: Vec<_> = xs.iter().copied().filter(|x| !x.is_nan()).collect();
        let mean = sum(&valid) / valid.len() as f64;
        for (op, expected) in [(Builtin::Sum, sum(&valid)), (Builtin::Avg, mean)] {
            let Value::Float(got) = aggregate(op, &v).unwrap() else {
                panic!("expected float")
            };
            assert_eq!(got.to_bits(), num::canonical(expected).to_bits(), "{op:?} on {xs:?}");
        }
        let squares: Vec<_> = valid.iter().map(|x| (x - mean) * (x - mean)).filter(|d| !d.is_nan()).collect();
        for op in [Builtin::Var, Builtin::Svar, Builtin::Dev, Builtin::Sdev] {
            let sample = matches!(op, Builtin::Svar | Builtin::Sdev);
            let denominator = squares.len() as f64 - if sample { 1.0 } else { 0.0 };
            let variance = if valid.is_empty() || (sample && valid.len() == 1) {
                f64::NAN
            } else if squares.is_empty() {
                0.0 // q 4.1 returns positive zero for all-null deviations.
            } else {
                sum(&squares) / denominator
            };
            let expected = num::canonical(if matches!(op, Builtin::Dev | Builtin::Sdev) { variance.sqrt() } else { variance });
            let Value::Float(got) = aggregate(op, &v).unwrap() else { panic!("expected float") };
            assert_eq!(got.to_bits(), expected.to_bits(), "{op:?} on {xs:?}");
        }
    };
    let special = [0.0, -0.0, f64::from_bits(1), f64::NAN, f64::INFINITY, f64::NEG_INFINITY,
        f64::from_bits(0xfff8_0000_1234_5678), 1.0, 1e16, -1e16, 0.1, f64::MAX];
    let mut random = fastrand::Rng::with_seed(0x8145);
    for n in [0, 1, 2, 7, 8, 9, 15, 16, 17, 127, 1025] {
        check(&vec![f64::NAN; n]);
        check(&vec![f64::INFINITY; n]);
        check(&[1e16, 0.0, 1.0, 0.1, -1e16, f64::NAN].into_iter().cycle().take(n).collect::<Vec<_>>());
        for _ in 0..32 {
            let values: Vec<_> = (0..n).map(|_| {
                if random.bool() { special[random.usize(..special.len())] } else { f64::from_bits(random.u64(..)) }
            }).collect();
            check(&values);
            check(&values.into_iter().filter(|x| x.is_finite() && x.abs() < 1e100).collect::<Vec<_>>());
        }
    }
    // Each gap shifts every subsequent input into a different lane.
    for n in [31, 32, 33, 63, 64, 65, 257] {
        let pattern = [0.1, 0.3, 1e16, -1.0, -0.0, 0.5, 1.0, -1e16, 1.1];
        for gap in 0..=n {
            let mut xs: Vec<_> = pattern.into_iter().cycle().take(n).collect();
            if gap < n {
                xs[gap] = f64::from_bits(0xfff0_0000_0000_0123);
            }
            check(&xs);
            if gap > 0 {
                xs[gap - 1] = f64::INFINITY;
                check(&xs);
            }
        }
    }
    /*
     * Vary the occupancy of each mask, including its high bit. Finite
     * means exercise the same compact order on the second pass.
     */
    for filled in 0..=64 {
        for prefix in [0, 8, 24] {
            let mut xs = vec![0.1; prefix];
            xs.extend((0..201).map(|i| {
                if (i * 13 + 19) % 64 < filled {
                    [1e16, -0.0, 1.0, 0.1, -1e16][i % 5]
                } else {
                    f64::from_bits(0x7ff0_0000_0000_0001)
                }
            }));
            check(&xs);
        }
    }

    let mut changing = Vec::new();
    for filled in [1, 63, 24, 64, 0, 7] {
        changing.extend((0..4103).map(|i| {
            if i % 64 < filled {
                [1.0, -0.0, -0.1, -1e16, 1e16, 0.01, 0.1][i % 7]
            } else {
                f64::NAN
            }
        }));
    }
    check(&changing);
    changing.reverse();
    check(&changing);
}

#[test]
fn float_reductions_preserve_types_nulls_and_first_equal_bits() {
    let edge = [0.0, -0.0, 1.0, -1.0, 1e16, -1e16, f64::INFINITY, f64::NEG_INFINITY,
        f64::from_bits(0xfff8_0000_1234_5678)];
    let mut random = fastrand::Rng::with_seed(145);
    for n in [0, 1, 2, 7, 8, 9, 17, 1000] {
        for j in 0..16 {
            let xs: Vec<_> = (0..n).map(|i| match j {
                0 => f64::NAN,
                1 => edge[i % 2],
                2 => edge[1 - i % 2],
                3 => edge[i % 6],
                _ => edge[random.usize(..edge.len())],
            }).collect();
            let valid: Vec<_> = non_null(&xs).collect();
            let sum = float_sum(valid.iter().copied());
            let mean = if valid.is_empty() { f64::NAN } else { sum / valid.len() as f64 };
            for tag in [9, 15] {
                let col = if tag == 9 { Column::Floats(xs.clone().into()) } else { Column::Datetimes(xs.clone().into()) };
                let input = Value::Vector(col.with_attr(crate::Attr::Grouped));
                let check = |op, expected: f64| {
                    let actual = aggregate(op, &input).unwrap();
                    let bits = match (&actual, tag, op) {
                        (Value::Datetime(v), 15, Builtin::Sum | Builtin::Min | Builtin::Max) => v.to_bits(),
                        (Value::Float(v), 9, _) | (Value::Float(v), 15, Builtin::Avg) => v.to_bits(),
                        _ => panic!("unexpected {actual:?} for {tag} {op:?}"),
                    };
                    assert_eq!(bits, num::canonical(expected).to_bits(), "tag {tag}, {op:?}, n={n}");
                };
                check(Builtin::Sum, sum);
                check(Builtin::Avg, mean);
                check(Builtin::Min, valid.iter().copied().fold(f64::INFINITY, |a, b| if b < a { b } else { a }));
                check(Builtin::Max, valid.iter().copied().fold(f64::NEG_INFINITY, |a, b| if b > a { b } else { a }));
                if tag == 9 { check(Builtin::Prd, valid.iter().product()); }
                else { assert!(aggregate(Builtin::Prd, &input).is_err()); }
                assert_eq!(super::attr_of(&input), crate::Attr::Grouped);
            }
        }
    }
}

#[test]
fn ring_mavg_msum_and_parallel_long_msum_match_reference_bit_for_bit() {
    let special = [
        0.0, -0.0, 1.0, -1.0, 0.123456789, 1e16, -1e16, f64::NAN, f64::INFINITY, f64::NEG_INFINITY,
    ];
    let mut rng = fastrand::Rng::with_seed(0x4147);
    for len in [0, 1, 2, 19, 20, 21, 100, 4097] {
        for mode in 0..4 {
            let xs: Vec<f64> = (0..len)
                .map(|i| match mode {
                    0 => 100.0 + 0.123456789 * ((i % 97) as f64),
                    1 => special[i % 8], // finite + NaN + 1e16
                    2 => special[i % special.len()], // includes +/-Inf
                    _ => {
                        if rng.u8(..16) == 0 {
                            special[rng.usize(..special.len())]
                        } else {
                            rng.f64() * 100.0 - 50.0
                        }
                    }
                })
                .collect();
            let col = Column::Floats(xs.clone().into());
            for width in [1usize, 2, 5, 20, 64] {
                let expected_msum = window_sums(&col, width as i64, |x| x).unwrap();
                let got_msum = msum_float_ring(&xs, width);
                assert_eq!(got_msum.len(), expected_msum.len());
                for (i, (&g, &e)) in got_msum.iter().zip(&expected_msum).enumerate() {
                    assert_eq!(
                        g.to_bits(),
                        e.to_bits(),
                        "msum mismatch len={len} mode={mode} w={width} i={i}: {g} vs {e}"
                    );
                }

                let nulls = super::null_mask(&col);
                let expected_mavg: Vec<f64> = expected_msum
                    .iter()
                    .zip(window_counts(&nulls, width as i64))
                    .map(|(&s, c)| if s.is_nan() { s } else { num::canonical(s / c as f64) })
                    .collect();
                let got_mavg = mavg_float_ring(&xs, width);
                for (i, (&g, &e)) in got_mavg.iter().zip(&expected_mavg).enumerate() {
                    assert_eq!(
                        g.to_bits(),
                        e.to_bits(),
                        "mavg mismatch len={len} mode={mode} w={width} i={i}: {g} vs {e}"
                    );
                }
            }
        }
    }

    // Parallel long msum bit-identity across chunk boundaries, nulls, and wrapping overflow.
    let n = 150_000usize;
    let longs: Vec<i64> = (0..n)
        .map(|i| match i % 29 {
            0 => i64::MIN,
            1 => i64::MAX,
            2 => -i64::MAX,
            _ => rng.i64(-10_000..10_000),
        })
        .collect();
    for width in [1usize, 2, 20, 128] {
        let mut expected = longs.clone();
        let mut running = 0i64;
        for v in &mut expected {
            if *v != i64::MIN {
                running = running.wrapping_add(*v);
            }
            *v = running;
        }
        for i in (0..n).rev() {
            expected[i] = if i < width {
                expected[i]
            } else {
                expected[i].wrapping_sub(expected[i - width])
            };
        }
        assert_eq!(msum_long_parallel(&longs, width, 4), expected);
    }
}

#[test]
fn var_state_and_mdev_float_ring_match_reference() {
    // VarState precision with huge anchor shift + parallel Chan combine + special values.
    let mut rng = fastrand::Rng::with_seed(0x9a41_u64);
    let data: Vec<f64> = (0..2000)
        .map(|i| {
            if i == 0 {
                1.0e9
            } else if i % 17 == 0 {
                f64::NAN
            } else {
                100.0 + (rng.u32(..1000) as f64) * 0.01
            }
        })
        .collect();
    let col = Column::Floats(data.clone().into());
    for (sample, sqrt) in [(false, false), (true, false), (false, true), (true, true)] {
        let raw = variance(&col, sample).unwrap();
        let expected = if sqrt { raw.sqrt() } else { raw };
        let mut full = VarState::default();
        for &x in &data {
            full.push(x);
        }
        let got_full = full.finish(sample, sqrt);
        assert!((got_full - expected).abs() <= expected.abs() * 1e-12 + 1e-12);

        let mut left = VarState::default();
        let mut right = VarState::default();
        for &x in &data[..777] {
            left.push(x);
        }
        for &x in &data[777..] {
            right.push(x);
        }
        left.combine(right);
        let got_split = left.finish(sample, sqrt);
        assert!((got_split - expected).abs() <= expected.abs() * 1e-12 + 1e-12);
    }

    // Special values checked against q 4.1, including signed zero.
    assert!(VarState::default().finish(false, false).is_nan());
    let mut one = VarState::default();
    one.push(42.0);
    assert_eq!(one.finish(false, false), 0.0);
    assert!(one.finish(true, false).is_nan());
    let mut pos_inf = VarState::default();
    pos_inf.push(1.0);
    pos_inf.push(f64::INFINITY);
    assert_eq!(pos_inf.finish(false, false), f64::INFINITY);
    let mut pos_only = VarState::default();
    pos_only.push(f64::INFINITY);
    assert_eq!(pos_only.finish(false, false).to_bits(), 0);
    assert!(pos_only.finish(true, false).is_nan());
    let mut both_inf = VarState::default();
    both_inf.push(f64::INFINITY);
    both_inf.push(f64::NEG_INFINITY);
    assert_eq!(both_inf.finish(false, false).to_bits(), 0);
    assert_eq!(both_inf.finish(true, false).to_bits(), 0);

    // mdev_float_ring bit-for-bit identity against prefix-sum reference across NaN/inf/-0.0.
    for len in [0usize, 1, 2, 7, 16, 64, 257] {
        for mode in 0..3 {
            let xs: Vec<f64> = (0..len)
                .map(|i| match mode {
                    0 => (rng.i32(-50..50) as f64) * 0.25,
                    1 => match i % 7 {
                        0 => f64::NAN,
                        1 => -0.0,
                        _ => (rng.i32(-20..20) as f64) * 0.5,
                    },
                    _ => match i % 13 {
                        0 => f64::INFINITY,
                        3 => f64::NEG_INFINITY,
                        5 => f64::NAN,
                        _ => (rng.i32(-10..10) as f64) * 0.25,
                    },
                })
                .collect();
            let col = Column::Floats(xs.clone().into());
            let nulls = super::null_mask(&col);
            for width in [1usize, 2, 3, 5, 20, 64] {
                let s1 = window_sums(&col, width as i64, |x| x).unwrap();
                let s2 = window_sums(&col, width as i64, |x| x * x).unwrap();
                let expected: Vec<f64> = s1
                    .iter()
                    .zip(&s2)
                    .zip(window_counts(&nulls, width as i64))
                    .map(|((&a, &b), count)| {
                        let c = count as f64;
                        let mean = a / c;
                        num::canonical((b / c - mean * mean).sqrt())
                    })
                    .collect();
                let got = mdev_float_ring(&xs, width);
                assert_eq!(got.len(), expected.len());
                for (i, (&g, &e)) in got.iter().zip(&expected).enumerate() {
                    assert_eq!(
                        g.to_bits(),
                        e.to_bits(),
                        "mdev mismatch len={len} mode={mode} w={width} i={i}: {g} vs {e}"
                    );
                }
            }
        }
    }
}

#[test]
fn merging_small_spreads_around_a_large_offset_preserves_the_mean_difference() {
    // Center the two-pass reference before accumulating. The values are
    // quantized f64 inputs, not the exact decimal values before conversion.
    for mut seed in [1u64, 1099] {
        let mut values = Vec::new();
        for i in 0..131_072 {
            if i % 13 == 0 {
                values.push(f64::NAN);
            } else {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                values.push(1e9 + (seed % 100) as f64 * 0.01);
            }
        }
        let centered: Vec<f64> = values.iter().filter(|x| x.is_finite()).map(|x| x - 1e9).collect();
        let n = centered.len() as f64;
        let mean = centered.iter().sum::<f64>() / n;
        let expected = (centered.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
        let mut combined = VarState::default();
        for chunk in values.chunks(65_536) {
            combined.combine(VarState::from_float_slice(chunk));
        }
        let got = combined.finish(false, true);
        assert!((got - expected).abs() < 1e-10, "{got} vs {expected}");
    }
}
