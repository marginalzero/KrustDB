//! Exact 128-bit decimal arithmetic (up to 38 significant digits) with
//! round-ties-away-from-zero and 256-bit intermediate widening.

use std::cmp::Ordering;

use super::error::{SqlError, SqlErrorCode, SqlErrorPhase};

pub const MAX_PRECISION: u8 = 38;

/// Maximum magnitude representable in `DECIMAL(38, 0)`: `10^38 - 1`.
pub const MAX_COEFF: i128 = 99_999_999_999_999_999_999_999_999_999_999_999_999;

/// Exact power of 10 for `0..=38`.
pub fn pow10(exp: u8) -> Option<i128> {
    if exp > MAX_PRECISION {
        return None;
    }
    Some(10i128.pow(u32::from(exp)))
}

/// Format an exact decimal coefficient and scale canonically (e.g. `123, 2` -> `"1.23"`).
pub fn format_decimal(coeff: i128, scale: u8) -> String {
    if scale == 0 {
        return coeff.to_string();
    }
    let neg = coeff < 0;
    let abs = coeff.unsigned_abs();
    let digits = abs.to_string();
    let scale_usize = usize::from(scale);
    let mut out = String::with_capacity(digits.len() + scale_usize + 2);
    if neg {
        out.push('-');
    }
    if digits.len() <= scale_usize {
        out.push_str("0.");
        for _ in 0..(scale_usize - digits.len()) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let split = digits.len() - scale_usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    }
    out
}

/// Classify a decimal literal string (no exponent) and return `(coeff, precision, scale)`.
///
/// Follows R rules: preserve written fractional scale and count significant
/// whole digits, with at least one total digit (and max 38).
pub fn parse_decimal_literal(raw: &str, negative: bool) -> Result<(i128, u8, u8), SqlError> {
    let (whole_raw, frac_raw) = raw.split_once('.').unwrap_or((raw, ""));
    let whole_trimmed = whole_raw.trim_start_matches('0');
    let scale_usize = frac_raw.len();
    if scale_usize > usize::from(MAX_PRECISION) {
        return Err(SqlError::new(
            SqlErrorCode::NumericValueOutOfRange,
            SqlErrorPhase::Bind,
            format!("decimal literal scale {scale_usize} exceeds maximum {MAX_PRECISION}"),
        ));
    }
    let whole_digits = if whole_trimmed.is_empty() { 0 } else { whole_trimmed.len() };
    let precision_usize = (whole_digits + scale_usize).max(1);
    if precision_usize > usize::from(MAX_PRECISION) {
        return Err(SqlError::new(
            SqlErrorCode::NumericValueOutOfRange,
            SqlErrorPhase::Bind,
            format!("decimal literal precision {precision_usize} exceeds maximum {MAX_PRECISION}"),
        ));
    }
    let mut digits = String::with_capacity(whole_trimmed.len() + frac_raw.len());
    digits.push_str(whole_trimmed);
    digits.push_str(frac_raw);
    let abs: u128 = if digits.is_empty() {
        0
    } else {
        digits.parse().map_err(|_| {
            SqlError::new(
                SqlErrorCode::NumericValueOutOfRange,
                SqlErrorPhase::Bind,
                format!("decimal literal '{raw}' out of range"),
            )
        })?
    };
    if abs > MAX_COEFF as u128 {
        return Err(SqlError::new(
            SqlErrorCode::NumericValueOutOfRange,
            SqlErrorPhase::Bind,
            format!("decimal literal '{raw}' out of range"),
        ));
    }
    let coeff = if negative && abs != 0 {
        -(abs as i128)
    } else {
        abs as i128
    };
    Ok((coeff, precision_usize as u8, scale_usize as u8))
}

/// Compute result `(precision, scale)` for decimal addition / subtraction.
pub fn add_type(p1: u8, s1: u8, p2: u8, s2: u8) -> (u8, u8) {
    let i1 = p1.saturating_sub(s1);
    let i2 = p2.saturating_sub(s2);
    let scale = s1.max(s2);
    let precision = (i1.max(i2) + 1 + scale).min(MAX_PRECISION);
    (precision, scale)
}

/// Compute result `(precision, scale)` for decimal multiplication.
pub fn mul_type(p1: u8, s1: u8, p2: u8, s2: u8) -> Result<(u8, u8), SqlError> {
    let scale = s1.saturating_add(s2);
    if scale > MAX_PRECISION {
        return Err(SqlError::new(
            SqlErrorCode::DatatypeMismatch,
            SqlErrorPhase::Bind,
            format!("decimal multiplication scale {scale} exceeds maximum {MAX_PRECISION}"),
        ));
    }
    let precision = p1.saturating_add(p2).min(MAX_PRECISION).max(scale.max(1));
    Ok((precision, scale))
}

/// Compute result `(precision, scale)` for decimal division.
pub fn div_type(p1: u8, s1: u8, p2: u8, s2: u8) -> Result<(u8, u8), SqlError> {
    let i1 = p1.saturating_sub(s1);
    let int_cap = i1.saturating_add(s2);
    let scale = (s1.saturating_add(p2).saturating_add(1)).max(6);
    if scale > MAX_PRECISION {
        return Err(SqlError::new(
            SqlErrorCode::DatatypeMismatch,
            SqlErrorPhase::Bind,
            format!("decimal division scale {scale} exceeds maximum {MAX_PRECISION}"),
        ));
    }
    let precision = int_cap.saturating_add(scale).min(MAX_PRECISION).max(scale.max(1));
    Ok((precision, scale))
}

/// Rescale a signed coefficient from `from_scale` to `to_scale`, rounding ties
/// away from zero on scale reduction.
pub fn rescale(coeff: i128, from_scale: u8, to_scale: u8) -> Result<i128, SqlError> {
    if from_scale == to_scale {
        return check_bounds(coeff);
    }
    if to_scale > from_scale {
        let diff = to_scale - from_scale;
        let factor = pow10(diff).ok_or_else(overflow)?;
        let res = coeff.checked_mul(factor).ok_or_else(overflow)?;
        check_bounds(res)
    } else {
        let diff = from_scale - to_scale;
        if diff > MAX_PRECISION {
            return Ok(0);
        }
        let divisor = pow10(diff).ok_or_else(overflow)? as u128;
        let neg = coeff < 0;
        let abs = coeff.unsigned_abs();
        let q = abs / divisor;
        let r = abs % divisor;
        let rounded = if r.saturating_mul(2) >= divisor { q + 1 } else { q };
        if rounded > MAX_COEFF as u128 {
            return Err(overflow());
        }
        Ok(if neg && rounded != 0 { -(rounded as i128) } else { rounded as i128 })
    }
}

/// Add two decimals at a common scale `target_scale`.
pub fn add(a: i128, sa: u8, b: i128, sb: u8, target_scale: u8) -> Result<i128, SqlError> {
    let ra = rescale(a, sa, target_scale)?;
    let rb = rescale(b, sb, target_scale)?;
    let sum = ra.checked_add(rb).ok_or_else(overflow)?;
    check_bounds(sum)
}

/// Subtract two decimals at a common scale `target_scale`.
pub fn sub(a: i128, sa: u8, b: i128, sb: u8, target_scale: u8) -> Result<i128, SqlError> {
    let ra = rescale(a, sa, target_scale)?;
    let rb = rescale(b, sb, target_scale)?;
    let diff = ra.checked_sub(rb).ok_or_else(overflow)?;
    check_bounds(diff)
}

/// Multiply two decimals using exact 256-bit intermediate product.
pub fn mul(a: i128, sa: u8, b: i128, sb: u8, target_scale: u8) -> Result<i128, SqlError> {
    let raw_scale = sa.saturating_add(sb);
    let neg = (a < 0) ^ (b < 0);
    let prod = mul_u128(a.unsigned_abs(), b.unsigned_abs());
    let scaled = if target_scale == raw_scale {
        prod
    } else if target_scale > raw_scale {
        let factor = pow10(target_scale - raw_scale).ok_or_else(overflow)? as u128;
        mul_u256_u128(prod, factor).ok_or_else(overflow)?
    } else {
        let diff = raw_scale - target_scale;
        let divisor = pow10(diff).ok_or_else(overflow)? as u128;
        div_round_half_away_u256(prod, divisor)?
    };
    let val = u256_to_u128(scaled).ok_or_else(overflow)?;
    if val > MAX_COEFF as u128 {
        return Err(overflow());
    }
    Ok(if neg && val != 0 { -(val as i128) } else { val as i128 })
}

/// Divide two decimals with exact 256-bit numerator scaling and round ties away from zero.
pub fn div(a: i128, sa: u8, b: i128, sb: u8, target_scale: u8) -> Result<i128, SqlError> {
    if b == 0 {
        return Err(SqlError::new(
            SqlErrorCode::DivisionByZero,
            SqlErrorPhase::Execute,
            "division by zero",
        ));
    }
    let neg = (a < 0) ^ (b < 0);
    // Result = (a / 10^sa) / (b / 10^sb) * 10^target_scale = (a * 10^(target_scale + sb - sa)) / b.
    let exp = i32::from(target_scale) + i32::from(sb) - i32::from(sa);
    let q_u256 = if exp >= 0 {
        let mut num = U256::from_u128(a.unsigned_abs());
        let mut rem_exp = exp as u8;
        while rem_exp > 0 {
            let step = rem_exp.min(38);
            let factor = pow10(step).ok_or_else(overflow)? as u128;
            num = mul_u256_u128(num, factor).ok_or_else(overflow)?;
            rem_exp -= step;
        }
        div_round_half_away_u256(num, b.unsigned_abs())?
    } else {
        let factor = pow10((-exp) as u8).ok_or_else(overflow)? as u128;
        let denom = mul_u128(b.unsigned_abs(), factor);
        div_round_half_away_u256_u256(U256::from_u128(a.unsigned_abs()), denom)?
    };
    let val = u256_to_u128(q_u256).ok_or_else(overflow)?;
    if val > MAX_COEFF as u128 {
        return Err(overflow());
    }
    Ok(if neg && val != 0 { -(val as i128) } else { val as i128 })
}

/// Compare two decimals at arbitrary scales without losing precision.
pub fn cmp_decimal(a: i128, sa: u8, b: i128, sb: u8) -> Ordering {
    if sa == sb {
        return a.cmp(&b);
    }
    let sign_a = a.signum();
    let sign_b = b.signum();
    if sign_a != sign_b {
        return sign_a.cmp(&sign_b);
    }
    let (pa, pb) = if sa < sb {
        let f = pow10(sb - sa).unwrap_or(1) as u128;
        (mul_u128(a.unsigned_abs(), f), U256::from_u128(b.unsigned_abs()))
    } else {
        let f = pow10(sa - sb).unwrap_or(1) as u128;
        (U256::from_u128(a.unsigned_abs()), mul_u128(b.unsigned_abs(), f))
    };
    let abs_ord = pa.cmp(&pb);
    if sign_a < 0 { abs_ord.reverse() } else { abs_ord }
}

/// Check that a coefficient fits within `DECIMAL(precision, scale)`.
pub fn check_precision(coeff: i128, precision: u8) -> Result<i128, SqlError> {
    let limit = pow10(precision).ok_or_else(overflow)? as u128;
    if coeff.unsigned_abs() >= limit {
        return Err(overflow());
    }
    Ok(coeff)
}

fn check_bounds(coeff: i128) -> Result<i128, SqlError> {
    if coeff.unsigned_abs() > MAX_COEFF as u128 {
        Err(overflow())
    } else {
        Ok(coeff)
    }
}

fn overflow() -> SqlError {
    SqlError::new(
        SqlErrorCode::NumericValueOutOfRange,
        SqlErrorPhase::Execute,
        "decimal value out of range",
    )
}

/// Exact unsigned 256-bit integer (big-endian limbs: `[hi_hi, hi_lo, lo_hi, lo_lo]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct U256([u64; 4]);

impl U256 {
    pub const ZERO: Self = Self([0; 4]);

    pub fn from_u128(v: u128) -> Self {
        Self([0, 0, (v >> 64) as u64, v as u64])
    }

    pub fn is_zero(self) -> bool {
        self.0 == [0; 4]
    }
}

pub fn u256_to_u128(v: U256) -> Option<u128> {
    if v.0[0] != 0 || v.0[1] != 0 {
        return None;
    }
    Some((u128::from(v.0[2]) << 64) | u128::from(v.0[3]))
}

pub fn mul_u128(a: u128, b: u128) -> U256 {
    let a_limbs = [(a >> 64) as u64, a as u64];
    let b_limbs = [(b >> 64) as u64, b as u64];
    let mut out = [0u64; 4];
    for i in (0..2).rev() {
        let mut carry = 0u128;
        for j in (0..2).rev() {
            let idx = i + j + 1;
            let prod = u128::from(a_limbs[i]) * u128::from(b_limbs[j]) + u128::from(out[idx]) + carry;
            out[idx] = prod as u64;
            carry = prod >> 64;
        }
        out[i] = (u128::from(out[i]) + carry) as u64;
    }
    U256(out)
}

fn mul_u256_u128(a: U256, b: u128) -> Option<U256> {
    let b_hi = b >> 64;
    let b_lo = b & ((1u128 << 64) - 1);
    let mut out = [0u64; 4];
    for (bi, bv) in [(0usize, b_lo), (1usize, b_hi)] {
        if bv == 0 {
            continue;
        }
        let mut carry = 0u128;
        for ai in (0..4).rev() {
            if ai < bi {
                if a.0[ai] != 0 {
                    return None;
                }
                continue;
            }
            let target = ai - bi;
            let prod = u128::from(a.0[ai]) * bv + u128::from(out[target]) + carry;
            out[target] = prod as u64;
            carry = prod >> 64;
        }
        if carry != 0 {
            return None;
        }
    }
    Some(U256(out))
}

fn add_one_u256(mut v: U256) -> Result<U256, SqlError> {
    for i in (0..4).rev() {
        let (next, ovf) = v.0[i].overflowing_add(1);
        v.0[i] = next;
        if !ovf {
            return Ok(v);
        }
    }
    Err(overflow())
}

fn sub_u256(a: U256, b: U256) -> U256 {
    let mut out = [0u64; 4];
    let mut borrow = 0u64;
    for i in (0..4).rev() {
        let (d1, b1) = a.0[i].overflowing_sub(b.0[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        out[i] = d2;
        borrow = u64::from(b1 || b2);
    }
    U256(out)
}

fn shl1_u256(v: U256) -> (U256, bool) {
    let top = (v.0[0] >> 63) != 0;
    let out = [
        (v.0[0] << 1) | (v.0[1] >> 63),
        (v.0[1] << 1) | (v.0[2] >> 63),
        (v.0[2] << 1) | (v.0[3] >> 63),
        v.0[3] << 1,
    ];
    (U256(out), top)
}

fn div_rem_u256(num: U256, den: U256) -> (U256, U256) {
    let mut q = [0u64; 4];
    let mut rem = U256::ZERO;
    for limb_idx in 0..4 {
        let limb = num.0[limb_idx];
        for bit in (0..64).rev() {
            let (shifted, carry) = shl1_u256(rem);
            rem = shifted;
            rem.0[3] |= (limb >> bit) & 1;
            if carry || rem >= den {
                rem = sub_u256(rem, den);
                q[limb_idx] |= 1u64 << bit;
            }
        }
    }
    (U256(q), rem)
}

fn div_round_half_away_u256(num: U256, den: u128) -> Result<U256, SqlError> {
    div_round_half_away_u256_u256(num, U256::from_u128(den))
}

fn div_round_half_away_u256_u256(num: U256, den: U256) -> Result<U256, SqlError> {
    let (q, rem) = div_rem_u256(num, den);
    let (twice_rem, carry) = shl1_u256(rem);
    if carry || twice_rem >= den {
        add_one_u256(q)
    } else {
        Ok(q)
    }
}
