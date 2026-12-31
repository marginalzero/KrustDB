//! `$`: casts between numeric and temporal types, symbols from strings,
//! parsing text with an upper-case type letter, and `string`.
use super::{dict, linalg, num, simple, table, type_err, Simple};
use crate::{Column, error::QError, literal, sym::Sym, value::{NANOS_PER_DAY, Value}};

/// A cast target: a type number, and whether text is parsed into it.
#[derive(Clone, Copy)]
struct Target {
    t: i16,
    parse: bool,
    /// `` `$ ``: text becomes a symbol.
    symbol: bool,
    /// `0h$` and `"*"$`: unchanged.
    identity: bool,
}

impl Target {
    fn of(t: i16) -> Self {
        Self { t, parse: false, symbol: false, identity: false }
    }
}

const NAMES: [(&str, i16); 18] = [
    ("boolean", 1), ("guid", 2), ("byte", 4), ("short", 5), ("int", 6), ("long", 7), ("real", 8), ("float", 9),
    ("char", 10), ("symbol", 11), ("timestamp", 12), ("month", 13), ("date", 14), ("datetime", 15),
    ("timespan", 16), ("minute", 17), ("second", 18), ("time", 19),
];

const LETTERS: &str = " bg xhijefcspmdznuvt";

pub(crate) fn letter_type(c: u8) -> Option<i16> {
    LETTERS.bytes().position(|l| l == c.to_ascii_lowercase() && l != b' ').map(|p| p as i16)
}

pub(crate) fn named_type(name: &str) -> Option<i16> {
    NAMES.iter().find_map(|&(n, tag)| (name == n).then_some(tag))
}

/// Whether a symbol names a type, so that `` `name$x `` is a cast rather
/// than an enumeration.
pub(crate) fn is_type_name(name: &str) -> bool {
    name.is_empty() || named_type(name).is_some()
}

fn target(x: &Value) -> Result<Target, QError> {
    match x {
        Value::Char(b'*') => Ok(Target { identity: true, ..Target::of(0) }),
        Value::Char(c) => {
            let t = letter_type(*c).ok_or_else(type_err)?;
            Ok(Target { parse: c.is_ascii_uppercase(), ..Target::of(t) })
        }
        Value::Symbol(s) if s.is_empty() => Ok(Target { symbol: true, ..Target::of(11) }),
        Value::Symbol(s) => s.as_utf8().and_then(named_type).map(Target::of).ok_or_else(type_err),
        Value::Short(_) | Value::Int(_) | Value::Long(_) => {
            let n = super::as_long(x).expect("integral");
            if n == 0 {
                return Ok(Target { identity: true, ..Target::of(0) });
            }
            if (1..=19).contains(&n) && n != 3 { Ok(Target::of(n as i16)) } else { Err(type_err()) }
        }
        _ => Err(type_err()),
    }
}

/// `x$y`.
pub(crate) fn cast(x: &Value, y: &Value) -> Result<Value, QError> {
    if linalg::is_float_operand(x) && linalg::is_float_operand(y) {
        return linalg::mmu(x, y);
    }
    // `n$text` pads or truncates to `n` characters.
    if let (Some(n), Value::Vector(Column::Chars(text))) = (super::as_long(x).filter(|_| !matches!(x, Value::Short(_))), y) {
        let width = n.unsigned_abs() as usize;
        let mut out: Vec<u8> = Vec::with_capacity(width);
        if n >= 0 {
            out.extend(text.iter().copied().take(width));
            out.resize(width, b' ');
        } else {
            let skip = text.len().saturating_sub(width);
            out.resize(width.saturating_sub(text.len()), b' ');
            out.extend(text.iter().copied().skip(skip));
        }
        return Ok(Value::Vector(Column::Chars(out.into())));
    }
    if matches!((x, y), (Value::Long(_) | Value::Int(_), Value::Char(_))) || (matches!(x, Value::Long(_) | Value::Int(_)) && super::as_long(x).is_some_and(|n| n > 0) && !matches!(y, Value::Vector(Column::Chars(_)))) {
        return Err(type_err());
    }
    let target = target(x)?;
    if target.identity {
        return Ok(y.clone());
    }
    if target.parse && !matches!(y, Value::Char(_) | Value::Vector(Column::Chars(_)) | Value::List(_)) {
        return Err(type_err());
    }
    cast_to(target, y)
}

fn chars_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Char(c) => Some(vec![*c]),
        Value::Vector(Column::Chars(v)) => Some(v.to_vec()),
        _ => None,
    }
}

fn trim_ascii_spaces(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|&b| b != b' ').unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|&b| b != b' ').map_or(start, |i| i + 1);
    &bytes[start..end]
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(start, |i| i + 1);
    &bytes[start..end]
}

pub(crate) fn empty_column_for(t: i16) -> Option<Column> {
    Some(match t {
        1 => Column::Bools(Vec::new().into()),
        2 => Column::Guids(Vec::new().into()),
        4 => Column::Bytes(Vec::new().into()),
        5 => Column::Shorts(Vec::new().into()),
        6 => Column::Ints(Vec::new().into()),
        7 => Column::Longs(Vec::new().into()),
        8 => Column::Reals(Vec::new().into()),
        9 => Column::Floats(Vec::new().into()),
        10 => Column::Chars(Vec::new().into()),
        11 => Column::Symbols(Vec::new().into()),
        12 => Column::Timestamps(Vec::new().into()),
        13 => Column::Months(Vec::new().into()),
        14 => Column::Dates(Vec::new().into()),
        15 => Column::Datetimes(Vec::new().into()),
        16 => Column::Timespans(Vec::new().into()),
        17 => Column::Minutes(Vec::new().into()),
        18 => Column::Seconds(Vec::new().into()),
        19 => Column::Times(Vec::new().into()),
        _ => return None,
    })
}

fn symbol_text(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}

/// Parse one field without constructing a temporary q character vector.
fn hex_field(bytes: &[u8]) -> u8 {
    if !(1..=2).contains(&bytes.len()) { return 0; }
    bytes.iter().try_fold(0, |sum, &b| char::from(b).to_digit(16).map(|d| sum * 16 + d as u8)).unwrap_or(0)
}

fn guid_field(bytes: &[u8]) -> [u8; 16] {
    if bytes.contains(&b'.') || bytes.contains(&b':') {
        let Some(address) = std::str::from_utf8(bytes).ok().and_then(|s| s.parse::<std::net::IpAddr>().ok()) else { return [0;16] };
        let address = match address {
            std::net::IpAddr::V4(v) => v.to_ipv6_mapped(),
            std::net::IpAddr::V6(v) => v,
        };
        let octets = address.octets();
        if bytes.contains(&b'.') && octets[12..] == [128, 0, 0, 0] { return [0;16]; }
        return octets;
    }
    let digits = match bytes.len() {
        36 => bytes,
        38 if bytes[0] == b'{' => &bytes[1..],
        _ => return [0;16],
    };
    let offsets = [0,2,4,6,9,11,14,16,19,21,24,26,28,30,32,34];
    offsets.map(|i| hex_field(&digits[i..i+2]))
}

pub(crate) fn parse_text_field(tag: i16, bytes: &[u8]) -> Value {
    let trimmed = trim_ascii_whitespace(bytes);
    match tag {
        1 => Value::Bool(matches!(trimmed, [b'1' | b't' | b'T' | b'x' | b'X' | b'y' | b'Y'])),
        2 => Value::Guid(guid_field(trimmed)),
        4 => Value::Byte(hex_field(trimmed)),
        11 => Value::Symbol(Sym::from_bytes(trim_ascii_whitespace(symbol_text(bytes)))),
        10 => Value::Char(if trimmed.len() == 1 { trimmed[0] } else { b' ' }),
        _ => parse(tag, String::from_utf8_lossy(bytes).trim()),
    }
}

fn cast_to(target: Target, y: &Value) -> Result<Value, QError> {
    // An enumeration casts to numbers as its indices.
    if !target.parse && !target.symbol && !target.identity && (1..=9).contains(&target.t) {
        match y {
            Value::Enum(_, i) => return cast_to(target, &Value::Int(*i)),
            Value::Vector(Column::Enums(_, v)) => return cast_to(target, &Value::Vector(Column::Ints(v.clone()))),
            _ => {}
        }
    }
    // Text becomes one atom: a symbol, or a parsed value.
    if let Some(raw) = chars_bytes(y) {
        if target.symbol {
            return Ok(Value::Symbol(Sym::from_bytes(trim_ascii_spaces(symbol_text(&raw)))));
        }
        if target.parse {
            return Ok(parse_text_field(target.t, &raw));
        }
        if target.t == 11 {
            return Err(type_err());
        }
    }
    if target.symbol && matches!(y, Value::Symbol(_) | Value::Vector(Column::Symbols(_))) {
        return Err(type_err());
    }
    match y {
        Value::List(items) if items.is_empty() && !target.parse => {
            if let Some(empty) = empty_column_for(target.t) {
                return Ok(Value::Vector(empty));
            }
            Ok(Value::List(Vec::new().into()))
        }
        Value::List(items) => Ok(Value::from_items(items.iter().map(|i| cast_to(target, i)).collect::<Result<_, _>>()?)),
        Value::Dict(d) => dict(d.keys().clone(), cast_to(target, d.values())?),
        Value::Table(t) => {
            let columns = t.columns().iter().map(|(n, c)| Ok((n.clone(), cast_to(target, &Value::column(c.clone()))?))).collect::<Result<Vec<_>, QError>>()?;
            table(columns)
        }
        _ => {
            let s = simple(y)?;
            Ok(num::finish(convert(target.t, &s)?, s.atom))
        }
    }
}

/// Parse text into an atom of type `t`; null when it does not parse.
/// `\z`: whether `"D"$` reads `xx/xx/yyyy` as day first (1) rather than
/// month first (0, the default). Process-wide, as in q.
pub(crate) static DATE_ORDER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

fn number(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

fn input_year(text: &str) -> Option<i32> {
    let n = i32::try_from(number(text)?).ok()?;
    match text.len() {
        1 | 2 => Some(n + if n < 50 { 2000 } else { 1900 }),
        3 | 4 if n > 0 => Some(n),
        _ => None,
    }
}

fn input_month(text: &str) -> Option<i32> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    if let Some(prefix) = text.get(..3) {
        MONTHS.iter().position(|m| m.eq_ignore_ascii_case(prefix)).map(|i| i as i32 + 1)
    } else {
        i32::try_from(number(text)?).ok().filter(|n| (1..=12).contains(n))
    }
}

/// Parse q date fields without allocating an array of components.
fn parse_date(text: &str) -> Option<i64> {
    let (year, month, day) = if let Some(sep) = ['/', '-', '.', ' '].into_iter().find(|&c| text.contains(c)) {
        let (a, rest) = text.split_once(sep)?;
        let (b, c) = rest.trim_start().split_once(sep)?;
        let c = c.trim_start();
        if a.len() == 4 && number(a).is_some() {
            (a, b, c)
        } else if b.len() > 2 || DATE_ORDER.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            (c, b, a)
        } else {
            (c, a, b)
        }
    } else {
        match text.len() {
            6 | 8 => {
                let (year, rest) = text.split_at(text.len() - 4);
                (year, &rest[..2], &rest[2..])
            }
            7 | 9 => (&text[5..], &text[2..5], &text[..2]),
            _ => return None,
        }
    };
    let year = input_year(year)?;
    let month = input_month(month)?;
    if let Some(day) = number(day) {
        return crate::value::date_days(year, month, i32::try_from(day).ok()?).map(i64::from);
    }
    /*
     * q feeds the null day into calendar arithmetic when a datetime was
     * supplied to the date reader. Its wrapped value is visible through IPC.
     */
    if day.split_once(['T', 'D']).is_some_and(|(d, clock)| number(d).is_some() && parse_clock(clock).is_some()) {
        let start = crate::value::date_days(year, month, 1)?;
        return Some(i64::from(start.wrapping_add(i32::MIN).wrapping_sub(1)));
    }
    None
}

/// A time of day as `hh:mm[:ss[.fff…]]`, or as digits `hhmm[ss[fff…]]`, in
/// nanoseconds.
fn parse_clock(text: &str) -> Option<i64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let fields: Vec<i64> = if whole.contains(':') {
        whole.split(':').map(number).collect::<Option<_>>()?
    } else {
        let digits = if whole.len() % 2 == 1 && whole.len() < 6 { format!("0{whole}") } else { whole.to_owned() };
        if digits.len() > 6 {
            // `hhmmssfff`: the fraction follows the seconds.
            let (clock, rest) = digits.split_at(6);
            let mut fields: Vec<i64> = clock.as_bytes().chunks(2).map(|c| number(std::str::from_utf8(c).ok()?)).collect::<Option<_>>()?;
            let mut nanos: String = rest.chars().take(9).collect();
            while nanos.len() < 9 { nanos.push('0'); }
            fields.push(number(&nanos)?);
            return Some(fields[0] * 3_600_000_000_000 + fields[1] * 60_000_000_000 + fields[2] * 1_000_000_000 + fields[3]);
        }
        digits.as_bytes().chunks(2).map(|c| number(std::str::from_utf8(c).ok()?)).collect::<Option<_>>()?
    };
    if fields.is_empty() || fields.len() > 3 || fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut nanos = String::from(fraction);
    while nanos.len() < 9 { nanos.push('0'); }
    let scale = [3_600_000_000_000, 60_000_000_000, 1_000_000_000];
    fields.iter().zip(scale).try_fold(nanos.parse::<i64>().ok()?, |total, (field, scale)| {
        total.checked_add(field.checked_mul(scale)?)
    })
}

/// Text as a temporal value of type `t`, for the forms q reads beyond its
/// own literals. `None` leaves the text to the literal parser.
fn parse_temporal(t: i16, text: &str) -> Option<Value> {
    const DAY: i64 = 86_400_000_000_000;
    match t {
        14 => Some(match parse_date(text) {
            Some(d) => Value::Date(d as i32),
            None if text.contains(['T', 'D', ' ']) => return None,
            None => Value::Date(i32::MIN),
        }),
        13 => {
            let (year, month) = match text.split_once(['.', '-']) {
                Some(parts) => parts,
                None if matches!(text.len(), 4 | 6) => text.split_at(text.len() - 2),
                None => return None,
            };
            let months = input_year(year).zip(input_month(month))
                .map(|(year, month)| (year - 2000) * 12 + month - 1);
            Some(Value::Month(months.unwrap_or(i32::MIN)))
        }
        // A datetime in q's own form keeps the literal reader's rounding.
        15 if text.get(4..5) == Some(".") && text.contains('T') => None,
        12 | 15 => {
            // Epoch seconds; longer digit runs are not read.
            if let Some(n) = number(text) {
                let nanos = if text.len() <= 10 { (n - 946_684_800) * 1_000_000_000 } else { i64::MIN };
                return Some(if t == 12 { Value::Timestamp(nanos) } else if nanos == i64::MIN { Value::Datetime(f64::NAN) } else { Value::Datetime(nanos as f64 / DAY as f64) });
            }
            let at = text.find(['T', 'D', ' '])?;
            let days = parse_date(&text[..at])?;
            let clock = text[at + 1..].trim_end_matches('Z');
            // An offset such as `+01:00` is ignored, as q does.
            let clock = match clock.rfind(['+', '-']) { Some(i) if i > 0 => &clock[..i], _ => clock };
            let clock = parse_clock(clock)?;
            if t == 15 { return Some(Value::Datetime(days as f64 + clock as f64 / DAY as f64)); }
            let nanos = if days.unsigned_abs() <= literal::MAX_TIMESTAMP_DATE {
                days.checked_mul(DAY).and_then(|date| date.checked_add(clock)).unwrap_or(i64::MIN)
            } else { i64::MIN };
            Some(Value::Timestamp(nanos))
        }
        16..=19 if number(text).is_some() => {
            let nanos = parse_clock(text)?;
            Some(match t {
                16 => Value::Timespan(nanos),
                17 => Value::Minute((nanos / 60_000_000_000) as i32),
                18 => Value::Second((nanos / 1_000_000_000) as i32),
                _ => Value::Time((nanos / 1_000_000) as i32),
            })
        }
        _ => None,
    }
}

fn parse(t: i16, text: &str) -> Value {
    let null = num::atom_i(t, i64::MIN);
    if !text.is_ascii() { return null; }
    if matches!(t, 12..=19) && let Some(value) = parse_temporal(t, text) {
        return value;
    }
    if matches!(t, 5..=7) {
        match text {
            "0W" => return num::atom_i(t, i64::MAX),
            "-0W" => return num::atom_i(t, -i64::MAX),
            _ => {}
        }
        let digits = text.strip_prefix('-').unwrap_or(text);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return null;
        }
        let limit = match t { 5 => i64::from(i16::MAX), 6 => i64::from(i32::MAX), _ => i64::MAX };
        return match text.parse::<i64>() {
            Ok(n) if n.unsigned_abs() <= limit as u64 => num::atom_i(t, n),
            _ => null,
        };
    }
    if matches!(t, 8 | 9) {
        let value = match text {
            "inf" | "0w" => f64::INFINITY,
            "-inf" | "-0w" => f64::NEG_INFINITY,
            text => match text.parse::<f64>() {
                Ok(f) if !text.contains(['i', 'n', 'I', 'N']) => f,
                _ => f64::NAN,
            },
        };
        return num::atom_f(t, value);
    }
    let Ok(value) = literal::literal(&[text]) else {
        return if matches!(t, 8 | 9 | 15) {
            num::atom_f(t, f64::NAN)
        } else {
            null
        };
    };
    let Some(s) = Simple::of(&value) else { return null };
    convert(t, &s).map(|c| c.item(0)).unwrap_or(null)
}

/// Round a float to the nearest long, as casts do.
fn round(f: f64) -> i64 {
    if f.is_nan() {
        i64::MIN
    } else if f >= i64::MAX as f64 {
        i64::MAX
    } else if f <= -(i64::MAX as f64) {
        i64::MIN + 1
    } else {
        (f + 0.5_f64.copysign(f)).trunc() as i64
    }
}

/// Clamp a long to type `t`'s range, saturating to its infinities.
fn saturate(t: i16, n: i64) -> i64 {
    let limit = match t {
        5 => i64::from(i16::MAX),
        6 | 13 | 14 | 17..=19 => i64::from(i32::MAX),
        _ => return n,
    };
    match n {
        i64::MIN => n,
        n if n >= limit => i64::MAX,
        n if n <= -limit => i64::MIN + 1,
        n => n,
    }
}

/// Convert a column to type `t`.
fn convert(t: i16, s: &Simple) -> Result<Column, QError> {
    let from = s.t();
    if from == t {
        return Ok(s.col.with_attr(crate::items::Attr::None));
    }
    if t == 11 || from == 11 || t == 2 || from == 2 {
        return Err(type_err());
    }
    let numberish = |t: i16| num::is_num(t) || t == 10 || num::is_temporal(t);
    if !numberish(from) || !numberish(t) {
        return Err(type_err());
    }
    // Between temporal types: through nanoseconds or days.
    if num::is_temporal(from) && num::is_temporal(t) {
        if num::is_span(from) && num::is_point(t) {
            return Err(type_err());
        }
        return temporal(t, s);
    }
    if num::is_floaty(t) {
        return Ok(num::column_f(t, num::floats(&s.col).ok_or_else(type_err)?));
    }
    let longs: Vec<i64> = if num::is_floaty(from) {
        num::floats(&s.col).unwrap().into_iter().map(round).collect()
    } else {
        // Widening keeps values: `"j"$0Wh` is 32767.
        num::ints(&s.col).ok_or_else(type_err)?
    };
    if t == 1 {
        if num::is_floaty(from) {
            return Ok(Column::Bools(num::floats(&s.col).unwrap().into_iter().map(|f| f != 0.0).collect()));
        }
        return Ok(Column::Bools(longs.into_iter().map(|n| n != 0).collect()));
    }
    Ok(num::column_i(t, longs.into_iter().map(|n| saturate(t, n)).collect()))
}

fn temporal(t: i16, s: &Simple) -> Result<Column, QError> {
    let from = s.t();
    // Points to days or months.
    let nanos = num::to_nanos(&s.col).ok_or_else(type_err)?;
    let day = NANOS_PER_DAY;
    let special = |n: i64| n == i64::MIN || n == i64::MAX || n == i64::MIN + 1;
    Ok(match t {
        12 | 16 => {
            if from == 14 || from == 13 {
                // Out of range dates saturate to the timestamp infinities.
                let days = num::ints(&s.col).unwrap();
                let v = nanos.iter().zip(&days).map(|(&n, &d)| {
                    if special(d) { if d == i64::MAX { i64::MAX } else { n } }
                    else if from == 14 && (d.checked_mul(day).is_none() || d.abs() > 106_751) { if d > 0 { i64::MAX } else { i64::MIN + 1 } }
                    else { n }
                }).collect();
                num::column_i(t, v)
            } else {
                num::column_i(t, nanos)
            }
        }
        14 => num::column_i(14, nanos.into_iter().map(|n| if special(n) { n } else { n.div_euclid(day) }).collect()),
        13 => {
            num::column_i(13, nanos.into_iter().map(|n| {
                if special(n) { return n; }
                let (year, month, _) = ymd(n.div_euclid(day));
                (year - 2000) * 12 + month - 1
            }).collect())
        }
        15 => Column::Datetimes(nanos.into_iter().map(|n| if n == i64::MIN { f64::NAN } else if n == i64::MAX { f64::INFINITY } else if n == i64::MIN + 1 { f64::NEG_INFINITY } else { n as f64 / day as f64 }).collect()),
        17..=19 => {
            let unit = match t { 17 => 60_000_000_000, 18 => 1_000_000_000, _ => 1_000_000 };
            let of_day = num::is_point(from);
            num::column_i(t, nanos.into_iter().map(|n| {
                if special(n) { return n; }
                let n = if of_day { n.rem_euclid(day) } else { n };
                n.div_euclid(unit)
            }).collect())
        }
        _ => return Err(type_err()),
    })
}

/// `string`: an atom's text as chars; lists item by item.
pub(crate) fn string(x: &Value) -> Result<Value, QError> {
    string_digits(x, crate::value::DisplayOptions::default().digits())
}

/// `string` with floats to `digits` significant digits (`\P`).
pub(crate) fn string_digits(x: &Value, digits: usize) -> Result<Value, QError> {
    let text = |atom: &Value| text(atom, digits);
    match x {
        Value::Vector(Column::Chars(v)) => Ok(Value::List(v.iter().map(|&c| Value::Vector(Column::Chars(vec![c].into()))).collect())),
        Value::Vector(Column::Symbols(v)) => Ok(Value::List(
            v.iter()
                .map(|s| Value::Vector(Column::Chars(s.as_bytes().to_vec().into())))
                .collect(),
        )),
        Value::Vector(c) => Ok(Value::List((0..c.len()).map(|i| text(&c.item(i))).collect())),
        Value::List(items) => Ok(Value::List(items.iter().map(|i| string_digits(i, digits)).collect::<Result<_, _>>()?)),
        Value::Dict(d) => dict(d.keys().clone(), string_digits(d.values(), digits)?),
        Value::Table(t) => {
            let columns = t.columns().iter().map(|(n, c)| {
                let Value::List(strings) = string_digits(&Value::column(c.clone()), digits)? else { return Err(type_err()) };
                Ok((n.clone(), Column::Mixed(strings)))
            }).collect::<Result<Vec<_>, QError>>()?;
            crate::Table::new(columns).map(|t| Value::Table(std::sync::Arc::new(t))).map_err(|_| type_err())
        }
        Value::Unit => Ok(Value::Vector(Column::Chars(b"::".to_vec().into()))),
        Value::Char(c) => Ok(Value::Vector(Column::Chars(vec![*c].into()))),
        atom if Column::singleton(atom).is_some() => Ok(text(atom)),
        other => Ok(Value::Vector(Column::Chars(other.to_string().into_bytes().into()))),
    }
}

/// An atom's text: empty for a null, a symbol's spelling, a char itself.
fn text(atom: &Value, digits: usize) -> Value {
    let bytes = match atom {
        Value::Symbol(s) => s.as_bytes().to_vec(),
        Value::Enum(d, i) => return text(&d.resolve_value(*i), digits),
        Value::Char(c) => vec![*c],
        atom if super::atom_is_null(atom) && !matches!(atom, Value::Guid(_)) => Vec::new(),
        atom => crate::value::atom_body_digits(atom, digits).into_bytes(),
    };
    Value::Vector(Column::Chars(bytes.into()))
}


/// (year, month, day) of a day count since 2000-01-01.
pub(crate) fn ymd(days: i64) -> (i64, i64, i64) {
    let z = days + 10_957 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// What a temporal atom says about its day and its time of day: the day
/// count since 2000-01-01, months since 2000.01, and nanoseconds into the
/// day. `None` for a part the type does not have.
struct Parts {
    days: Option<i64>,
    months: Option<i64>,
    nanos: Option<i64>,
}

fn parts(atom: &Value) -> Option<Parts> {
    const MS: i64 = 1_000_000;
    let of_day = |n: i64| n.rem_euclid(NANOS_PER_DAY);
    Some(match atom {
        Value::Date(d) => Parts { days: Some(i64::from(*d)), months: None, nanos: None },
        Value::Month(m) => Parts { days: None, months: Some(i64::from(*m)), nanos: None },
        Value::Timestamp(n) => Parts { days: Some(n.div_euclid(NANOS_PER_DAY)), months: None, nanos: Some(of_day(*n)) },
        Value::Datetime(f) => {
            let n = (f * NANOS_PER_DAY as f64).round() as i64;
            Parts { days: Some(n.div_euclid(NANOS_PER_DAY)), months: None, nanos: Some(of_day(n)) }
        }
        Value::Timespan(n) => Parts { days: None, months: None, nanos: Some(*n) },
        Value::Time(t) => Parts { days: None, months: None, nanos: Some(i64::from(*t) * MS) },
        Value::Minute(m) => Parts { days: None, months: None, nanos: Some(i64::from(*m) * 60_000 * MS) },
        Value::Second(s) => Parts { days: None, months: None, nanos: Some(i64::from(*s) * 1000 * MS) },
        _ => return None,
    })
}

/// A temporal part of one atom: `year`, `mm`, `dd`, `week`, `hh`, `uu`
/// or `ss`. Nulls give `0Ni`, infinities `0Wi`.
fn part_of(name: &str, atom: &Value, week_start: i32) -> Result<Value, QError> {
    let p = parts(atom).ok_or_else(type_err)?;
    let wanted_day = matches!(name, "year" | "mm" | "dd" | "week");
    // A temporal type without the part fails with the part's name.
    if wanted_day && p.days.is_none() && (p.months.is_none() || matches!(name, "dd" | "week")) || !wanted_day && p.nanos.is_none() {
        return Err(QError::with_text(crate::error::ErrorKind::Other, name));
    }
    if super::atom_is_null(atom) {
        return Ok(if name == "week" { Value::Date(i32::MIN) } else { Value::Int(i32::MIN) });
    }
    let infinite = match atom {
        Value::Date(d) | Value::Month(d) => d.abs() == i32::MAX,
        Value::Timestamp(n) | Value::Timespan(n) => n.abs() == i64::MAX,
        Value::Datetime(f) => f.is_infinite(),
        Value::Time(t) | Value::Minute(t) | Value::Second(t) => t.abs() == i32::MAX,
        _ => false,
    };
    if infinite {
        return Ok(Value::Int(i32::MAX));
    }
    let int = |n: i64| Value::Int(n as i32);
    let hours = |n: i64| n.div_euclid(3_600_000_000_000);
    Ok(match name {
        "year" => match p.months {
            Some(m) => int(2000 + m.div_euclid(12)),
            None => int(ymd(p.days.expect("checked")).0),
        },
        "mm" => match p.months {
            Some(m) => int(m.rem_euclid(12) + 1),
            None => int(ymd(p.days.expect("checked")).1),
        },
        "dd" => int(ymd(p.days.expect("checked")).2),
        "week" => {
            let d = p.days.expect("checked");
            Value::Date((d - (d - i64::from(week_start)).rem_euclid(7)) as i32)
        }
        "hh" => int(hours(p.nanos.expect("checked")).rem_euclid(24)),
        "uu" => int(p.nanos.expect("checked").div_euclid(60_000_000_000).rem_euclid(60)),
        _ => int(p.nanos.expect("checked").div_euclid(1_000_000_000).rem_euclid(60)),
    })
}

/// `` `year$x `` and the other temporal parts, of an atom or each item of
/// a list. `None` when `name` is not a part.
pub(crate) fn temporal_part(name: &str, x: &Value, week_start: i32) -> Option<Result<Value, QError>> {
    if !matches!(name, "year" | "mm" | "dd" | "week" | "hh" | "uu" | "ss") {
        return None;
    }
    Some(match super::items(x) {
        Some(items) if !matches!(x, Value::Dict(_) | Value::Table(_)) => items.iter().map(|i| part_of(name, i, week_start))
            .collect::<Result<Vec<_>, _>>().map(Value::from_items),
        _ => part_of(name, x, week_start),
    })
}

/// `x.name` for a temporal `x`: a part such as `d.year`, or a cast such as
/// `p.date`; `p.timespan` is the time of day.
pub(crate) fn dot_part(name: &str, x: &Value, week_start: i32) -> Result<Value, QError> {
    if let Some(result) = temporal_part(name, x, week_start) {
        return result;
    }
    let temporal = |v: &Value| parts(v).is_some();
    let all = match super::items(x) {
        Some(items) => !items.is_empty() && items.iter().all(temporal),
        None => temporal(x),
    };
    if !all {
        return Err(type_err());
    }
    match name {
        "timespan" => {
            let of_day = |v: &Value| match v {
                Value::Timestamp(n) => Value::Timespan(n.rem_euclid(NANOS_PER_DAY)),
                v => v.clone(),
            };
            match super::items(x) {
                Some(items) => Ok(Value::from_items(items.iter().map(of_day).collect())),
                None => Ok(of_day(x)),
            }
        }
        "month" | "date" | "time" | "minute" | "second" | "timestamp" => {
            super::dyad(crate::value::Builtin::Cast, &Value::Symbol(crate::sym::Sym::new(name)), x)
        }
        _ => Err(QError::with_text(crate::error::ErrorKind::Other, name)),
    }
}

/// `.Q.addmonths[d;n]`: the same day `n` months later; a day past the end
/// of that month runs into the next.
pub(crate) fn add_months(d: &Value, n: &Value) -> Result<Value, QError> {
    use crate::value::Builtin as B;
    let month = super::dyad(B::Cast, &Value::Char(b'm'), d)?;
    let first = super::dyad(B::Cast, &Value::Char(b'd'), &month)?;
    let offset = super::dyad(B::Subtract, d, &first)?;
    let shifted = super::dyad(B::Add, &month, n)?;
    let start = super::dyad(B::Cast, &Value::Char(b'd'), &shifted)?;
    super::dyad(B::Add, &start, &offset)
}

#[test]
fn month_parts_match_the_date_formatter_for_timestamp_days() {
    for d in -106752..=106751 {
        let formatted = Value::Date(d).to_string();
        let (y, m, _) = ymd(i64::from(d));
        assert_eq!(&formatted[..7], format!("{y:04}.{m:02}"));
    }
}
