//! Scalar functions, LIKE pattern matching, calendar/date/interval helpers,
//! and strict SQL casts.

use super::{
    decimal,
    error::{SqlError, SqlErrorCode, SqlErrorPhase},
    types::{SqlType, SqlValue},
};

/// Upper bound of valid Gregorian timestamp: `9999-12-31 23:59:59.999999999`.
/// Note: i64 nanosecond Unix range covers ~1677-09-21 to ~2262-04-11; years outside
/// `[1, 9999]` or overflowing `i64` nanoseconds report `22008`.
pub const MIN_YEAR: i32 = 1;
pub const MAX_YEAR: i32 = 9999;

pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(year) { 29 } else { 28 },
        _ => 0,
    }
}

pub fn ymd_to_days(year: i32, month: u32, day: u32) -> Result<i32, SqlError> {
    if !(MIN_YEAR..=MAX_YEAR).contains(&year)
        || !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
    {
        return Err(dt_overflow(format!("invalid date {year:04}-{month:02}-{day:02}")));
    }
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    i32::try_from(days).map_err(|_| dt_overflow("date out of representable range".into()))
}

pub fn days_to_ymd(days: i32) -> (i32, u32, u32) {
    let z = i64::from(days) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Add signed calendar months to a Unix day count, clamping day-of-month to month end (TIM-08).
pub fn add_months_to_date(days: i32, months: i32) -> Result<i32, SqlError> {
    let (y, m, d) = days_to_ymd(days);
    let total_months = i64::from(y) * 12 + i64::from(m as i32 - 1) + i64::from(months);
    let ny = total_months.div_euclid(12);
    let nm = (total_months.rem_euclid(12) + 1) as u32;
    if !(i64::from(MIN_YEAR)..=i64::from(MAX_YEAR)).contains(&ny) {
        return Err(dt_overflow("date out of range after month addition".into()));
    }
    let ny = ny as i32;
    let nd = d.min(days_in_month(ny, nm));
    ymd_to_days(ny, nm, nd)
}

/// Parse ISO date `YYYY-MM-DD`.
pub fn parse_date(text: &str) -> Result<i32, SqlError> {
    let s = text.trim();
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return Err(dt_overflow(format!("invalid date literal '{text}'")));
    }
    let y: i32 = parts[0].parse().map_err(|_| dt_overflow(format!("invalid year in '{text}'")))?;
    let m: u32 = parts[1].parse().map_err(|_| dt_overflow(format!("invalid month in '{text}'")))?;
    let d: u32 = parts[2].parse().map_err(|_| dt_overflow(format!("invalid day in '{text}'")))?;
    ymd_to_days(y, m, d)
}

/// Parse ISO time `HH:MM:SS[.fffffffff]` into nanoseconds since midnight.
pub fn parse_time(text: &str) -> Result<i64, SqlError> {
    let s = text.trim();
    if s.starts_with('-') {
        return Err(dt_overflow(format!("negative time literal '{text}'")));
    }
    let (hms, frac) = s.split_once('.').unwrap_or((s, ""));
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 || parts[0].len() != 2 || parts[1].len() != 2 || parts[2].len() != 2 {
        return Err(dt_overflow(format!("invalid time literal '{text}'")));
    }
    let h: i64 = parts[0].parse().map_err(|_| dt_overflow(format!("invalid hour in '{text}'")))?;
    let m: i64 = parts[1].parse().map_err(|_| dt_overflow(format!("invalid minute in '{text}'")))?;
    let sec: i64 = parts[2].parse().map_err(|_| dt_overflow(format!("invalid second in '{text}'")))?;
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) || !(0..=59).contains(&sec) {
        return Err(dt_overflow(format!("time out of range '{text}'")));
    }
    let nanos = parse_frac_nanos(frac, text, 9)?;
    Ok((h * 3600 + m * 60 + sec) * 1_000_000_000 + nanos)
}

fn parse_frac_nanos(frac: &str, original: &str, max_precision: u8) -> Result<i64, SqlError> {
    if frac.is_empty() {
        return Ok(0);
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(dt_overflow(format!("invalid fractional seconds in '{original}'")));
    }
    let cap = usize::from(max_precision.min(9));
    if frac.len() > cap && frac[cap..].bytes().any(|b| b != b'0') {
        return Err(dt_overflow(format!(
            "fractional seconds exceed precision {max_precision} in '{original}'"
        )));
    }
    let mut buf = [b'0'; 9];
    let take = frac.len().min(9);
    buf[..take].copy_from_slice(&frac.as_bytes()[..take]);
    Ok(std::str::from_utf8(&buf).unwrap().parse().unwrap())
}

/// Parse ISO timestamp `YYYY-MM-DD[T ]HH:MM:SS[.fff...][Z|±HH:MM]` with precision enforcement.
pub fn parse_timestamp_ns(text: &str, require_tz: bool, precision: u8) -> Result<i64, SqlError> {
    let s = text.trim();
    let sep = s.find(['T', 't', ' ']).ok_or_else(|| dt_overflow(format!("invalid timestamp '{text}'")))?;
    let date_part = &s[..sep];
    let rest = &s[sep + 1..];
    let (time_part, offset_secs) = if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
        (stripped, Some(0i64))
    } else if let Some(pos) = rest.rfind(['+', '-']) {
        let sign = if &rest[pos..pos + 1] == "+" { 1i64 } else { -1i64 };
        let off = &rest[pos + 1..];
        let (oh, om) = if let Some((h, m)) = off.split_once(':') {
            (h, m)
        } else if off.len() == 2 {
            (off, "00")
        } else if off.len() == 4 {
            (&off[..2], &off[2..])
        } else {
            return Err(dt_overflow(format!("invalid timezone offset in '{text}'")));
        };
        let hh: i64 = oh.parse().map_err(|_| dt_overflow(format!("invalid offset hour in '{text}'")))?;
        let mm: i64 = om.parse().map_err(|_| dt_overflow(format!("invalid offset minute in '{text}'")))?;
        if hh > 14 || mm >= 60 {
            return Err(dt_overflow(format!("timezone offset out of range in '{text}'")));
        }
        (&rest[..pos], Some(sign * (hh * 3600 + mm * 60)))
    } else {
        (rest, None)
    };
    if require_tz && offset_secs.is_none() {
        return Err(dt_overflow(format!("timestamp with time zone requires explicit offset in '{text}'")));
    }
    let days = parse_date(date_part)?;
    let (hms, frac) = time_part.split_once('.').unwrap_or((time_part, ""));
    let base_day_ns = parse_time(hms)?;
    let frac_ns = parse_frac_nanos(frac, text, precision)?;
    let day_ns = base_day_ns + frac_ns;
    let total = i128::from(days) * 86_400_000_000_000i128
        + i128::from(day_ns)
        - i128::from(offset_secs.unwrap_or(0)) * 1_000_000_000i128;
    i64::try_from(total).map_err(|_| dt_overflow(format!("timestamp out of range '{text}'")))
}

/// Parse an `INTERVAL 'value' unit` literal.
pub fn parse_interval(raw: &str, unit: &str) -> Result<SqlValue, SqlError> {
    let s = raw.trim();
    let (neg, body) = if let Some(b) = s.strip_prefix('-') {
        (true, b)
    } else if let Some(b) = s.strip_prefix('+') {
        (false, b)
    } else {
        (false, s)
    };
    let sign = if neg { -1i64 } else { 1i64 };
    match unit {
        "year" | "years" => {
            let n: i32 = body.parse().map_err(|_| dt_overflow(format!("invalid year interval '{raw}'")))?;
            let m = n.checked_mul(12).and_then(|v| if neg { v.checked_neg() } else { Some(v) }).ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalMonth(m))
        }
        "month" | "months" => {
            let n: i32 = body.parse().map_err(|_| dt_overflow(format!("invalid month interval '{raw}'")))?;
            let m = if neg { n.checked_neg() } else { Some(n) }.ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalMonth(m))
        }
        "day" | "days" => {
            let n: i64 = body.parse().map_err(|_| dt_overflow(format!("invalid day interval '{raw}'")))?;
            let ns = n.checked_mul(86_400_000_000_000).and_then(|v| v.checked_mul(sign)).ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalDayTime(ns))
        }
        "hour" | "hours" => {
            let n: i64 = body.parse().map_err(|_| dt_overflow(format!("invalid hour interval '{raw}'")))?;
            let ns = n.checked_mul(3_600_000_000_000).and_then(|v| v.checked_mul(sign)).ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalDayTime(ns))
        }
        "minute" | "minutes" => {
            let n: i64 = body.parse().map_err(|_| dt_overflow(format!("invalid minute interval '{raw}'")))?;
            let ns = n.checked_mul(60_000_000_000).and_then(|v| v.checked_mul(sign)).ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalDayTime(ns))
        }
        "second" | "seconds" => {
            let (whole, frac) = body.split_once('.').unwrap_or((body, ""));
            let secs: i64 = whole.parse().map_err(|_| dt_overflow(format!("invalid second interval '{raw}'")))?;
            let frac_ns = parse_frac_nanos(frac, raw, 9)?;
            let total = secs
                .checked_mul(1_000_000_000)
                .and_then(|v| v.checked_add(frac_ns))
                .and_then(|v| v.checked_mul(sign))
                .ok_or_else(|| dt_overflow("interval overflow".into()))?;
            Ok(SqlValue::IntervalDayTime(total))
        }
        other => Err(SqlError::new(
            SqlErrorCode::SyntaxError,
            SqlErrorPhase::Parse,
            format!("unsupported INTERVAL unit '{other}'"),
        )),
    }
}

pub fn format_date(days: i32) -> String {
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_time(nanos: i64) -> String {
    let h = nanos / 3_600_000_000_000;
    let rem = nanos % 3_600_000_000_000;
    let m = rem / 60_000_000_000;
    let rem = rem % 60_000_000_000;
    let s = rem / 1_000_000_000;
    let f = rem % 1_000_000_000;
    format!("{h:02}:{m:02}:{s:02}.{f:09}")
}

pub fn format_timestamp_ns(nanos: i64, with_tz: bool) -> String {
    let days = nanos.div_euclid(86_400_000_000_000) as i32;
    let tod = nanos.rem_euclid(86_400_000_000_000);
    if with_tz {
        format!("{} {}+00:00", format_date(days), format_time(tod))
    } else {
        format!("{} {}", format_date(days), format_time(tod))
    }
}

pub fn iso_dow(days: i32) -> i32 {
    (i64::from(days) + 3).rem_euclid(7) as i32 + 1
}

/// ISO 8601 week-numbering `(iso_year, iso_week)` for a Unix day count.
pub fn iso_year_week(days: i32) -> (i32, i32) {
    // Thursday of the same ISO week determines the ISO year.
    let dow = iso_dow(days); // 1=Mon .. 7=Sun
    let thursday = days + (4 - dow);
    let (iso_year, _, _) = days_to_ymd(thursday);
    let jan1 = ymd_to_days(iso_year, 1, 1).unwrap();
    let doy0 = thursday - jan1; // 0-based
    let week = doy0 / 7 + 1;
    (iso_year, week)
}

pub fn extract_field(field: &str, value: &SqlValue) -> Result<SqlValue, SqlError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    if let SqlValue::IntervalDayTime(ns) = value {
        return match field {
            "epoch" => Ok(SqlValue::BigInt(ns / 1_000_000_000)),
            "nanosecond" => Ok(SqlValue::BigInt(ns % 1_000_000_000)),
            other => Err(SqlError::new(
                SqlErrorCode::InvalidParameterValue,
                SqlErrorPhase::Bind,
                format!("unsupported EXTRACT({other}) on INTERVAL"),
            )),
        };
    }
    let (days, tod_ns) = match value {
        SqlValue::Date(d) => (*d, 0i64),
        SqlValue::Time(t) => (0, *t),
        SqlValue::Timestamp(ns) | SqlValue::TimestampTz(ns) => (
            ns.div_euclid(86_400_000_000_000) as i32,
            ns.rem_euclid(86_400_000_000_000),
        ),
        other => {
            return Err(SqlError::new(
                SqlErrorCode::DatatypeMismatch,
                SqlErrorPhase::Execute,
                format!("cannot EXTRACT from {}", other.data_type()),
            ));
        }
    };
    let (y, m, d) = days_to_ymd(days);
    match field {
        "year" => Ok(SqlValue::BigInt(i64::from(y))),
        "month" => Ok(SqlValue::BigInt(i64::from(m))),
        "day" => Ok(SqlValue::BigInt(i64::from(d))),
        "doy" => {
            let jan1 = ymd_to_days(y, 1, 1)?;
            Ok(SqlValue::BigInt(i64::from(days - jan1 + 1)))
        }
        "isodow" => Ok(SqlValue::BigInt(i64::from(iso_dow(days)))),
        "isoyear" => Ok(SqlValue::BigInt(i64::from(iso_year_week(days).0))),
        "week" => Ok(SqlValue::BigInt(i64::from(iso_year_week(days).1))),
        "quarter" => Ok(SqlValue::BigInt(i64::from((m - 1) / 3 + 1))),
        "hour" => Ok(SqlValue::BigInt(tod_ns / 3_600_000_000_000)),
        "minute" => Ok(SqlValue::BigInt((tod_ns % 3_600_000_000_000) / 60_000_000_000)),
        "second" => Ok(SqlValue::BigInt((tod_ns % 60_000_000_000) / 1_000_000_000)),
        "nanosecond" => Ok(SqlValue::BigInt(tod_ns % 1_000_000_000)),
        "epoch" => match value {
            SqlValue::Timestamp(ns) | SqlValue::TimestampTz(ns) => Ok(SqlValue::BigInt(ns.div_euclid(1_000_000_000))),
            SqlValue::Date(d) => Ok(SqlValue::BigInt(i64::from(*d) * 86_400)),
            _ => Err(dt_overflow(format!("unsupported EXTRACT(epoch) on {}", value.data_type()))),
        },
        other => Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Bind,
            format!("unknown EXTRACT field '{other}'"),
        )),
    }
}

pub fn date_trunc(unit: &str, value: &SqlValue) -> Result<SqlValue, SqlError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let (ns, is_tz) = match value {
        SqlValue::Timestamp(ns) => (*ns, false),
        SqlValue::TimestampTz(ns) => (*ns, true),
        SqlValue::Date(d) => (i64::from(*d) * 86_400_000_000_000, false),
        other => {
            return Err(SqlError::new(
                SqlErrorCode::DatatypeMismatch,
                SqlErrorPhase::Execute,
                format!("cannot DATE_TRUNC {}", other.data_type()),
            ));
        }
    };
    let days = ns.div_euclid(86_400_000_000_000) as i32;
    let (y, m, _) = days_to_ymd(days);
    let truncated = match unit {
        "second" => ns.div_euclid(1_000_000_000) * 1_000_000_000,
        "minute" => ns.div_euclid(60_000_000_000) * 60_000_000_000,
        "hour" => ns.div_euclid(3_600_000_000_000) * 3_600_000_000_000,
        "day" => i64::from(days) * 86_400_000_000_000,
        "week" => {
            let dow = iso_dow(days);
            i64::from(days - (dow - 1)) * 86_400_000_000_000
        }
        "month" => i64::from(ymd_to_days(y, m, 1)?) * 86_400_000_000_000,
        "quarter" => {
            let qm = ((m - 1) / 3) * 3 + 1;
            i64::from(ymd_to_days(y, qm, 1)?) * 86_400_000_000_000
        }
        "year" => i64::from(ymd_to_days(y, 1, 1)?) * 86_400_000_000_000,
        other => {
            return Err(SqlError::new(
                SqlErrorCode::InvalidParameterValue,
                SqlErrorPhase::Execute,
                format!("unknown DATE_TRUNC unit '{other}'"),
            ));
        }
    };
    Ok(if is_tz { SqlValue::TimestampTz(truncated) } else { SqlValue::Timestamp(truncated) })
}

pub fn sql_like(text: &str, pattern: &str, escape: Option<&str>) -> Result<bool, SqlError> {
    let esc_char = match escape {
        None => None,
        Some(s) => {
            let mut chars = s.chars();
            let ch = chars.next().ok_or_else(|| {
                SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "ESCAPE string cannot be empty")
            })?;
            if chars.next().is_some() {
                return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "ESCAPE string must be a single character"));
            }
            Some(ch)
        }
    };
    #[derive(Clone, Copy)]
    enum Pat { Any, One, Lit(char) }
    let mut compiled = Vec::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if esc_char == Some(ch) {
            let escaped = chars.next().ok_or_else(|| {
                SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "dangling ESCAPE character in LIKE pattern")
            })?;
            compiled.push(Pat::Lit(escaped));
        } else if ch == '%' {
            if !matches!(compiled.last(), Some(Pat::Any)) { compiled.push(Pat::Any); }
        } else if ch == '_' {
            compiled.push(Pat::One);
        } else {
            compiled.push(Pat::Lit(ch));
        }
    }
    let t: Vec<char> = text.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < compiled.len() {
            match compiled[pi] {
                Pat::Any => { star_pi = Some(pi); star_ti = ti; pi += 1; continue; }
                Pat::One => { ti += 1; pi += 1; continue; }
                Pat::Lit(c) if c == t[ti] => { ti += 1; pi += 1; continue; }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return Ok(false);
        }
    }
    while pi < compiled.len() && matches!(compiled[pi], Pat::Any) { pi += 1; }
    Ok(pi == compiled.len())
}

/// Lossless precision check when narrowing a timestamp to `precision < 9` (TIM-04).
pub fn check_timestamp_precision(ns: i64, precision: u8) -> Result<i64, SqlError> {
    if precision >= 9 {
        return Ok(ns);
    }
    let unit = 10i64.pow(u32::from(9 - precision));
    if ns.rem_euclid(unit) != 0 {
        return Err(dt_overflow(format!(
            "cannot narrow timestamp to precision {precision} without precision loss"
        )));
    }
    Ok(ns)
}

/// Bind-time check whether an explicit `CAST(from AS to)` is defined in profile R.
pub fn is_cast_allowed(from: SqlType, to: SqlType) -> bool {
    use SqlType::*;
    if from == Null || from == to {
        return true;
    }
    if from.is_varchar() && to.is_varchar() {
        return true;
    }
    match (from, to) {
        (f, t) if f.is_numeric() && t.is_numeric() => true,
        (f, t) if f.is_varchar() && (t.is_numeric() || matches!(t, Boolean | Date | Time | Timestamp | TimestampTz)) => true,
        (Boolean | Date | Time | Timestamp | TimestampTz, t) if t.is_varchar() => true,
        (f, t) if f.is_numeric() && t.is_varchar() => true,
        (Date, Timestamp | TimestampTz) => true,
        (Timestamp | TimestampTz, Date | Timestamp | TimestampTz) => true,
        _ => false,
    }
}

fn is_signed_int_syntax(s: &str) -> bool {
    let body = s
        .strip_prefix('-')
        .or_else(|| s.strip_prefix('+'))
        .unwrap_or(s);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

pub fn explicit_cast_with_precision(
    value: &SqlValue,
    target: SqlType,
    time_precision: Option<u8>,
) -> Result<SqlValue, SqlError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    if let SqlType::VarcharBounded(max_len) = target {
        let SqlValue::Varchar(text) = explicit_cast_with_precision(value, SqlType::Varchar, time_precision)? else {
            unreachable!();
        };
        if text.chars().count() > max_len as usize {
            return Err(SqlError::new(
                SqlErrorCode::StringDataRightTruncation,
                SqlErrorPhase::Execute,
                format!("value too long for type VARCHAR({max_len})"),
            ));
        }
        return Ok(SqlValue::Varchar(text));
    }
    if let SqlType::Char(len) = target {
        let SqlValue::Varchar(text) = explicit_cast_with_precision(value, SqlType::Varchar, time_precision)? else {
            unreachable!();
        };
        let trimmed = text.trim_end_matches(' ');
        if trimmed.chars().count() > len as usize {
            return Err(SqlError::new(
                SqlErrorCode::StringDataRightTruncation,
                SqlErrorPhase::Execute,
                format!("value too long for type CHAR({len})"),
            ));
        }
        let mut padded = trimmed.to_owned();
        for _ in trimmed.chars().count()..(len as usize) {
            padded.push(' ');
        }
        return Ok(SqlValue::Varchar(padded));
    }
    let prec = time_precision.unwrap_or(9);
    if value.data_type() == target {
        return match value {
            SqlValue::Timestamp(ns) => check_timestamp_precision(*ns, prec).map(SqlValue::Timestamp),
            SqlValue::TimestampTz(ns) => check_timestamp_precision(*ns, prec).map(SqlValue::TimestampTz),
            SqlValue::Time(ns) => check_timestamp_precision(*ns, prec).map(SqlValue::Time),
            other => Ok(other.clone()),
        };
    }
    match (value, target) {
        (SqlValue::SmallInt(v), SqlType::Integer) => Ok(SqlValue::Integer(i32::from(*v))),
        (SqlValue::SmallInt(v), SqlType::BigInt) => Ok(SqlValue::BigInt(i64::from(*v))),
        (SqlValue::Integer(v), SqlType::BigInt) => Ok(SqlValue::BigInt(i64::from(*v))),
        (SqlValue::BigInt(v), SqlType::Integer) => i32::try_from(*v).map(SqlValue::Integer).map_err(|_| range_err("INTEGER out of range")),
        (SqlValue::BigInt(v), SqlType::SmallInt) => i16::try_from(*v).map(SqlValue::SmallInt).map_err(|_| range_err("SMALLINT out of range")),
        (SqlValue::Integer(v), SqlType::SmallInt) => i16::try_from(*v).map(SqlValue::SmallInt).map_err(|_| range_err("SMALLINT out of range")),
        (SqlValue::SmallInt(v), SqlType::Decimal { precision, scale }) => {
            let c = decimal::check_precision(decimal::rescale(i128::from(*v), 0, scale)?, precision)?;
            Ok(SqlValue::Decimal { coeff: c, scale })
        }
        (SqlValue::Integer(v), SqlType::Decimal { precision, scale }) => {
            let c = decimal::check_precision(decimal::rescale(i128::from(*v), 0, scale)?, precision)?;
            Ok(SqlValue::Decimal { coeff: c, scale })
        }
        (SqlValue::BigInt(v), SqlType::Decimal { precision, scale }) => {
            let c = decimal::check_precision(decimal::rescale(i128::from(*v), 0, scale)?, precision)?;
            Ok(SqlValue::Decimal { coeff: c, scale })
        }
        (SqlValue::Decimal { coeff, scale: from_s }, SqlType::Decimal { precision, scale: to_s }) => {
            let c = decimal::check_precision(decimal::rescale(*coeff, *from_s, to_s)?, precision)?;
            Ok(SqlValue::Decimal { coeff: c, scale: to_s })
        }
        (SqlValue::Decimal { coeff, scale }, SqlType::SmallInt | SqlType::Integer | SqlType::BigInt) => {
            let div = decimal::pow10(*scale).ok_or_else(|| range_err("decimal scale overflow"))?;
            let int_val = *coeff / div;
            match target {
                SqlType::SmallInt => i16::try_from(int_val).map(SqlValue::SmallInt).map_err(|_| range_err("SMALLINT out of range")),
                SqlType::Integer => i32::try_from(int_val).map(SqlValue::Integer).map_err(|_| range_err("INTEGER out of range")),
                SqlType::BigInt => i64::try_from(int_val).map(SqlValue::BigInt).map_err(|_| range_err("BIGINT out of range")),
                _ => unreachable!(),
            }
        }
        (SqlValue::SmallInt(v), SqlType::Real) => Ok(SqlValue::Real(f32::from(*v))),
        (SqlValue::Integer(v), SqlType::Real) => Ok(SqlValue::Real(*v as f32)),
        (SqlValue::BigInt(v), SqlType::Real) => Ok(SqlValue::Real(*v as f32)),
        (SqlValue::SmallInt(v), SqlType::Double) => Ok(SqlValue::Double(f64::from(*v))),
        (SqlValue::Integer(v), SqlType::Double) => Ok(SqlValue::Double(f64::from(*v))),
        (SqlValue::BigInt(v), SqlType::Double) => Ok(SqlValue::Double(*v as f64)),
        (SqlValue::Real(v), SqlType::Double) => Ok(SqlValue::Double(f64::from(*v))),
        (SqlValue::Double(v), SqlType::Real) => Ok(SqlValue::Real(*v as f32)),
        (SqlValue::Decimal { coeff, scale }, SqlType::Double) => {
            decimal::format_decimal(*coeff, *scale).parse::<f64>().map(SqlValue::Double).map_err(|_| range_err("cannot cast decimal to DOUBLE"))
        }
        (SqlValue::Varchar(s), SqlType::SmallInt) => {
            let trimmed = s.trim();
            trimmed.parse::<i16>().map(SqlValue::SmallInt).map_err(|_| {
                if is_signed_int_syntax(trimmed) { range_err("SMALLINT out of range") } else { bad_text_numeric(s, target) }
            })
        }
        (SqlValue::Varchar(s), SqlType::Integer) => {
            let trimmed = s.trim();
            trimmed.parse::<i32>().map(SqlValue::Integer).map_err(|_| {
                if is_signed_int_syntax(trimmed) { range_err("INTEGER out of range") } else { bad_text_numeric(s, target) }
            })
        }
        (SqlValue::Varchar(s), SqlType::BigInt) => {
            let trimmed = s.trim();
            trimmed.parse::<i64>().map(SqlValue::BigInt).map_err(|_| {
                if is_signed_int_syntax(trimmed) { range_err("BIGINT out of range") } else { bad_text_numeric(s, target) }
            })
        }
        (SqlValue::Varchar(s), SqlType::Decimal { precision, scale }) => {
            let trimmed = s.trim();
            let (neg, body) = if let Some(b) = trimmed.strip_prefix('-') { (true, b) } else if let Some(b) = trimmed.strip_prefix('+') { (false, b) } else { (false, trimmed) };
            if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return Err(bad_text_numeric(s, target));
            }
            let (coeff, _, parsed_scale) = decimal::parse_decimal_literal(body, neg)?;
            let checked = decimal::check_precision(decimal::rescale(coeff, parsed_scale, scale)?, precision)?;
            Ok(SqlValue::Decimal { coeff: checked, scale })
        }
        (SqlValue::Varchar(s), SqlType::Double) => s.trim().parse::<f64>().map_err(|_| bad_text_numeric(s, target)).and_then(|f| {
            if f.is_nan() { Err(range_err("NaN not permitted in R")) } else { Ok(SqlValue::Double(f)) }
        }),
        (SqlValue::Varchar(s), SqlType::Boolean) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" => Ok(SqlValue::Boolean(true)),
            "false" | "f" => Ok(SqlValue::Boolean(false)),
            _ => Err(SqlError::new(SqlErrorCode::InvalidTextRepresentation, SqlErrorPhase::Execute, format!("invalid boolean syntax '{s}'"))),
        },
        (SqlValue::Varchar(s), SqlType::Date) => parse_date(s).map(SqlValue::Date),
        (SqlValue::Varchar(s), SqlType::Time) => parse_time(s).and_then(|ns| check_timestamp_precision(ns, prec)).map(SqlValue::Time),
        (SqlValue::Varchar(s), SqlType::Timestamp) => parse_timestamp_ns(s, false, prec).map(SqlValue::Timestamp),
        (SqlValue::Varchar(s), SqlType::TimestampTz) => parse_timestamp_ns(s, true, prec).map(SqlValue::TimestampTz),
        (SqlValue::Boolean(b), SqlType::Varchar) => Ok(SqlValue::Varchar(if *b { "true" } else { "false" }.into())),
        (SqlValue::SmallInt(v), SqlType::Varchar) => Ok(SqlValue::Varchar(v.to_string())),
        (SqlValue::Integer(v), SqlType::Varchar) => Ok(SqlValue::Varchar(v.to_string())),
        (SqlValue::BigInt(v), SqlType::Varchar) => Ok(SqlValue::Varchar(v.to_string())),
        (SqlValue::Decimal { coeff, scale }, SqlType::Varchar) => Ok(SqlValue::Varchar(decimal::format_decimal(*coeff, *scale))),
        (SqlValue::Real(v), SqlType::Varchar) => Ok(SqlValue::Varchar(v.to_string())),
        (SqlValue::Double(v), SqlType::Varchar) => Ok(SqlValue::Varchar(v.to_string())),
        (SqlValue::Date(d), SqlType::Varchar) => Ok(SqlValue::Varchar(format_date(*d))),
        (SqlValue::Time(t), SqlType::Varchar) => Ok(SqlValue::Varchar(format_time(*t))),
        (SqlValue::Timestamp(ns), SqlType::Varchar) => Ok(SqlValue::Varchar(format_timestamp_ns(*ns, false))),
        (SqlValue::TimestampTz(ns), SqlType::Varchar) => Ok(SqlValue::Varchar(format_timestamp_ns(*ns, true))),
        (SqlValue::Date(d), SqlType::Timestamp) => Ok(SqlValue::Timestamp(i64::from(*d) * 86_400_000_000_000)),
        (SqlValue::Date(d), SqlType::TimestampTz) => Ok(SqlValue::TimestampTz(i64::from(*d) * 86_400_000_000_000)),
        (SqlValue::Timestamp(ns), SqlType::Date) | (SqlValue::TimestampTz(ns), SqlType::Date) => {
            Ok(SqlValue::Date(ns.div_euclid(86_400_000_000_000) as i32))
        }
        (SqlValue::Timestamp(ns), SqlType::TimestampTz) => check_timestamp_precision(*ns, prec).map(SqlValue::TimestampTz),
        (SqlValue::TimestampTz(ns), SqlType::Timestamp) => check_timestamp_precision(*ns, prec).map(SqlValue::Timestamp),
        _ => Err(SqlError::new(SqlErrorCode::DatatypeMismatch, SqlErrorPhase::Execute, format!("cannot cast {} to {target}", value.data_type()))),
    }
}

pub fn explicit_cast(value: &SqlValue, target: SqlType) -> Result<SqlValue, SqlError> {
    explicit_cast_with_precision(value, target, None)
}

fn dt_overflow(msg: String) -> SqlError {
    SqlError::new(SqlErrorCode::DatetimeFieldOverflow, SqlErrorPhase::Execute, msg)
}

fn bad_text_numeric(text: &str, target: SqlType) -> SqlError {
    SqlError::new(
        SqlErrorCode::InvalidTextRepresentation,
        SqlErrorPhase::Execute,
        format!("invalid input syntax for type {target}: '{text}'"),
    )
}

fn range_err(msg: &str) -> SqlError {
    SqlError::new(SqlErrorCode::NumericValueOutOfRange, SqlErrorPhase::Execute, msg)
}
