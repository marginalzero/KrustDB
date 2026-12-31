//! Numeric and temporal literals.
//!
//! A word is one literal item: `42`, `1.5`, `2h`, `2026.12.01`, `10:00`, a
//! typed null such as `0Nh`, and so on. Words separated by blanks form one
//! vector. A type letter on the last word applies to all of them (`1 2 3h`,
//! `2026.11 2026.12m`); otherwise the items must share a type, except that
//! longs mixed with floats are all floats.
use crate::{Column, Value, value::{NANOS_PER_DAY, days_from_civil}};

/// The q type letters a literal may end with.
const SUFFIXES: &str = "hijefpmdznuvt";

/// What a word holds before the vector's type is settled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Integer(i64),
    Float(f64),
    /// A typed value, such as a date or `0Nh`.
    Typed(char, Item2),
}

/// The payload of a typed item: integral or floating.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Item2 {
    I(i64),
    F(f64),
}

/// Digits, with an optional `-`.
/// Calendar spelling accepted for timestamps. Integer casts can address the full i64 range.
pub(crate) const MAX_TIMESTAMP_DATE: u64 = 106_285;

fn all_digits(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// A whole number. The long null cannot be written as digits, and a
/// number too large for a long is no number at all (not a float).
fn integer(text: &str) -> Option<i64> {
    all_digits(text).then(|| text.parse().ok()).flatten().filter(|n| *n != i64::MIN)
}

fn float(text: &str) -> Option<f64> {
    let ok = !text.is_empty()
        && text.bytes().any(|b| b.is_ascii_digit())
        && text.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'-' | b'+'));
    ok.then(|| text.parse().ok()).flatten()
}

fn two(text: &str) -> Option<i64> {
    (text.len() == 2).then(|| integer(text)).flatten().filter(|n| *n >= 0)
}

/// `YYYY.MM.DD` as days since 2000-01-01.
fn date(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'.' || bytes[7] != b'.' {
        return None;
    }
    let year = integer(&text[..4])?;
    let (month, day) = (two(&text[5..7])?, two(&text[8..10])?);
    if !(1..=12).contains(&month) || day < 1 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let next = if month == 12 { days_from_civil(year + 1, 1, 1) } else { days_from_civil(year, month + 1, 1) };
    (days < next).then_some(days)
}

/// `YYYY.MM` as months since January 2000.
fn month(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 7 || bytes[4] != b'.' {
        return None;
    }
    let (year, month) = (integer(&text[..4])?, two(&text[5..7])?);
    (1..=12).contains(&month).then_some((year - 2000) * 12 + month - 1)
}

/// `hh:mm[:ss[.fraction]]`: nanoseconds, and how many parts and fraction
/// digits were written.
fn clock(text: &str) -> Option<(i64, usize, usize)> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    let parts: Vec<&str> = whole.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts.iter().skip(1).any(|p| p.len() != 2) {
        return None;
    }
    let hours = integer(parts[0]).filter(|h| *h >= 0)?;
    let minutes = two(parts[1]).filter(|m| *m < 60)?;
    let seconds = match parts.get(2) {
        Some(s) => two(s).filter(|s| *s < 60)?,
        None => 0,
    };
    let (nanos, digits) = match fraction {
        Some(f) if parts.len() == 3 && (1..=9).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            (f.parse::<i64>().ok()? * 10i64.pow(9 - f.len() as u32), f.len())
        }
        Some(_) => return None,
        None => (0, 0),
    };
    let seconds = hours.checked_mul(3600)?.checked_add(minutes * 60 + seconds)?;
    Some((seconds.checked_mul(1_000_000_000)?.checked_add(nanos)?, parts.len(), digits))
}

/// A time of day word: minute, second, time or (with 4 to 9 fraction
/// digits) timespan.
fn time_of_day(text: &str) -> Option<Item> {
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (nanos, parts, digits) = clock(rest)?;
    let sign = if negative { -1 } else { 1 };
    /*
     * Up to six fraction digits are a time, cut to milliseconds as q does
     * (`12:34:56.7890` is `12:34:56.789`); more are a timespan.
     */
    Some(match (parts, digits) {
        (2, _) => Item::Typed('u', Item2::I(sign * nanos / 60_000_000_000)),
        (3, 0) => Item::Typed('v', Item2::I(sign * nanos / 1_000_000_000)),
        (3, 1..=6) => Item::Typed('t', Item2::I(sign * nanos / 1_000_000)),
        _ => Item::Typed('n', Item2::I(sign * nanos)),
    })
}

/// A word with no type letter.
fn plain(word: &str) -> Option<Item> {
    match word {
        "0N" => return Some(Item::Integer(i64::MIN)),
        "0W" => return Some(Item::Integer(i64::MAX)),
        "-0W" => return Some(Item::Integer(i64::MIN + 1)),
        "0n" => return Some(Item::Float(f64::NAN)),
        "0w" => return Some(Item::Float(f64::INFINITY)),
        "-0w" => return Some(Item::Float(f64::NEG_INFINITY)),
        _ => {}
    }
    if all_digits(word) {
        return integer(word).map(Item::Integer);
    }
    if let Some(days) = date(word) {
        return Some(Item::Typed('d', Item2::I(days)));
    }
    if let Some((day, time)) = word.split_once('D') {
        // After `D` the time may be just hours: `0D12`, `2000.01.01D09`.
        let nanos = if time.is_empty() {
            0
        } else if time.bytes().all(|b| b.is_ascii_digit()) && time.len() <= 2 {
            integer(time)? * 3_600_000_000_000
        } else {
            clock(time)?.0
        };
        if let Some(days) = date(day) {
            if days.unsigned_abs() > MAX_TIMESTAMP_DATE { return None; }
            return Some(Item::Typed('p', Item2::I(days.checked_mul(NANOS_PER_DAY)?.checked_add(nanos)?)));
        }
        let (negative, days) = match day.strip_prefix('-') { Some(d) => (true, d), None => (false, day) };
        let total = integer(days).filter(|d| *d >= 0)?.checked_mul(NANOS_PER_DAY)?.checked_add(nanos)?;
        return Some(Item::Typed('n', Item2::I(if negative { -total } else { total })));
    }
    if let Some((day, time)) = word.split_once('T') {
        let days = date(day)?;
        let millis = if time.is_empty() { 0 } else { clock(time)?.0 / 1_000_000 };
        return Some(Item::Typed('z', Item2::F(days as f64 + millis as f64 / 86_400_000.0)));
    }
    if word.contains(':') {
        return time_of_day(word);
    }
    float(word).map(Item::Float)
}

/// A word read as type `letter`, from text without the letter.
fn typed(word: &str, letter: char) -> Option<Item> {
    let item = |payload| Some(Item::Typed(letter, payload));
    match word {
        "0N" => return item(Item2::I(i64::MIN)),
        "0W" => return item(Item2::I(i64::MAX)),
        "-0W" => return item(Item2::I(i64::MIN + 1)),
        _ => {}
    }
    match letter {
        'h'..='j' => item(Item2::I(integer(word)?)),
        'e' | 'f' => item(Item2::F(float(word)?)),
        'm' => item(Item2::I(month(word)?)),
        'd' => item(Item2::I(date(word)?)),
        _ => match plain(word)? {
            Item::Typed(found, payload) if found == letter => item(payload),
            // A bare time of day typed as a timespan, as in `10:00:00n`.
            Item::Typed('t'..='v', _) if letter == 'n' => item(Item2::I(clock(word.trim_start_matches('-'))?.0)),
            _ => None,
        },
    }
}

/// Map a long sentinel to the matching sentinel of a narrower type.
fn narrow<T: Copy>(n: i64, null: T, inf: T, neg_inf: T, convert: impl Fn(i64) -> Option<T>) -> Option<T> {
    match n {
        i64::MIN => Some(null),
        i64::MAX => Some(inf),
        n if n == i64::MIN + 1 => Some(neg_inf),
        n => convert(n),
    }
}

fn to_f64(payload: Item2) -> f64 {
    match payload {
        Item2::F(f) => f,
        Item2::I(i64::MIN) => f64::NAN,
        Item2::I(i64::MAX) => f64::INFINITY,
        Item2::I(n) if n == i64::MIN + 1 => f64::NEG_INFINITY,
        Item2::I(n) => n as f64,
    }
}

fn to_i64(payload: Item2) -> Option<i64> {
    match payload {
        Item2::I(n) => Some(n),
        Item2::F(_) => None,
    }
}

/// Build the atom of type `letter` (or `j` for an integer, `f` for a float).
/// A number equal to a type's null, such as `-32768h`, is not one.
fn atom(letter: char, payload: Item2) -> Option<Value> {
    let int32 = |n: i64| narrow(n, i32::MIN, i32::MAX, i32::MIN + 1, |n| i32::try_from(n).ok().filter(|v| *v != i32::MIN));
    Some(match letter {
        'h' => Value::Short(narrow(to_i64(payload)?, i16::MIN, i16::MAX, i16::MIN + 1, |n| i16::try_from(n).ok().filter(|v| *v != i16::MIN))?),
        'i' => Value::Int(int32(to_i64(payload)?)?),
        'j' => Value::Long(to_i64(payload)?),
        'e' => Value::Real(to_f64(payload) as f32),
        'f' => Value::Float(to_f64(payload)),
        'p' => Value::Timestamp(to_i64(payload)?),
        'm' => Value::Month(int32(to_i64(payload)?)?),
        'd' => Value::Date(int32(to_i64(payload)?)?),
        'z' => Value::Datetime(to_f64(payload)),
        'n' => Value::Timespan(to_i64(payload)?),
        'u' => Value::Minute(int32(to_i64(payload)?)?),
        'v' => Value::Second(int32(to_i64(payload)?)?),
        't' => Value::Time(int32(to_i64(payload)?)?),
        _ => return None,
    })
}

fn split_suffix(word: &str) -> (&str, Option<char>) {
    // Float null and infinities end in letters that are not type letters.
    if matches!(word, "0n" | "0w" | "-0w") {
        return (word, None);
    }
    match word.chars().last() {
        // `1e5` is an exponent, not a real; `2e` is a real.
        Some(c) if SUFFIXES.contains(c) && word.len() > 1 && !(c == 'e' && word[..word.len() - 1].contains('e')) => {
            (&word[..word.len() - 1], Some(c))
        }
        _ => (word, None),
    }
}

/// Byte literals: `0x2a` is an atom, `0x0102` a vector.
fn bytes(word: &str) -> Option<Value> {
    let hex = word.strip_prefix("0x")?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let padded = if hex.len() % 2 == 1 { format!("0{hex}") } else { hex.to_owned() };
    let values: Vec<u8> = (0..padded.len()).step_by(2).map(|i| u8::from_str_radix(&padded[i..i + 2], 16).ok()).collect::<Option<_>>()?;
    Some(if values.len() == 1 { Value::Byte(values[0]) } else { Value::Vector(Column::Bytes(values.into())) })
}

/// Booleans: `1b` is an atom, `101b` a vector.
fn booleans(word: &str) -> Option<Value> {
    let bits = word.strip_suffix('b')?;
    if bits.is_empty() || !bits.bytes().all(|b| b == b'0' || b == b'1') {
        return None;
    }
    let values: Vec<bool> = bits.bytes().map(|b| b == b'1').collect();
    Some(if values.len() == 1 { Value::Bool(values[0]) } else { Value::Vector(Column::Bools(values.into())) })
}

/// The typed null and infinity words: `0Nh`, `0Wi`, `-0We`, `0Ng` and so on.
fn sentinel(word: &str) -> Option<Value> {
    match word {
        "0Ng" => return Some(Value::Guid([0; 16])),
        // The char null is a blank.
        "0Nc" => return Some(Value::Char(b' ')),
        _ => {}
    }
    let (body, letter) = split_suffix(word);
    match (body, letter) {
        ("0N" | "0W" | "-0W", Some(letter)) => {
            let payload = match body { "0N" => i64::MIN, "0W" => i64::MAX, _ => i64::MIN + 1 };
            atom(letter, Item2::I(payload))
        }
        _ => None,
    }
}

/// Whether a word could be a byte or boolean literal, which stand alone.
pub(crate) fn standalone(word: &str) -> Option<Value> {
    bytes(word).or_else(|| booleans(word))
}

/// The value of one or more blank-separated words, or the index of the
/// word that cannot be read.
pub(crate) fn literal(words: &[&str]) -> Result<Value, usize> {
    if let [word] = words
        && let Some(value) = standalone(word).or_else(|| sentinel(word))
    {
        return Ok(value);
    }
    let (_, letter) = split_suffix(words.last().expect("at least one word"));
    let mut items = Vec::with_capacity(words.len());
    for (i, word) in words.iter().enumerate() {
        let (body, own) = split_suffix(word);
        let item = match (letter, i + 1 == words.len()) {
            (Some(letter), true) => typed(body, letter),
            (Some(letter), false) if own.is_none() => typed(word, letter),
            (None, _) => plain(word),
            _ => None,
        };
        items.push(item.ok_or(i)?);
    }
    // A word that reads but does not fit the vector's type is the error.
    if let Some(letter) = letter
        && let Some(i) = items.iter().position(|item| !matches!(item, Item::Typed(_, payload) if atom(letter, *payload).is_some()))
    {
        return Err(i);
    }
    if letter.is_none() && items.iter().all(|i| matches!(i, Item::Integer(_))) {
        if let [Item::Integer(n)] = items.as_slice() { return Ok(Value::Long(*n)); }
        let values = items.into_iter().map(|i| match i {
            Item::Integer(n) => n,
            _ => unreachable!("checked integers"),
        }).collect();
        return Ok(Value::Vector(Column::Longs(values)));
    }
    let values: Option<Vec<Value>> = match letter {
        Some(letter) => items.iter().map(|item| match item {
            Item::Typed(_, payload) => atom(letter, *payload),
            _ => None,
        }).collect(),
        None if items.iter().any(|item| matches!(item, Item::Float(_))) => items.iter().map(|item| match item {
            Item::Integer(n) => Some(Value::Float(to_f64(Item2::I(*n)))),
            Item::Float(f) => Some(Value::Float(*f)),
            Item::Typed(..) => None,
        }).collect(),
        /*
         * Times of different precision widen to the finest: `12:00 12:30:00`
         * is two seconds.
         */
        None if items.len() > 1 && items.iter().all(|item| matches!(item, Item::Typed('u' | 'v' | 't' | 'n', _))) => {
            const ORDER: [(char, i64); 4] = [('u', 60_000_000_000), ('v', 1_000_000_000), ('t', 1_000_000), ('n', 1)];
            let rank = |c: char| ORDER.iter().position(|(l, _)| *l == c).expect("a time letter");
            let finest = items.iter().map(|item| match item { Item::Typed(c, _) => rank(*c), _ => 0 }).max().expect("items");
            items.iter().map(|item| match item {
                Item::Typed(c, Item2::I(n)) => atom(ORDER[finest].0, Item2::I(n * ORDER[rank(*c)].1 / ORDER[finest].1)),
                _ => None,
            }).collect()
        }
        None => items.iter().map(|item| match item {
            Item::Integer(n) => Some(Value::Long(*n)),
            Item::Typed(letter, payload) => atom(*letter, *payload),
            Item::Float(_) => None,
        }).collect(),
    };
    let values = values.ok_or(0usize)?;
    if values.len() == 1 {
        return Ok(values.into_iter().next().expect("one value"));
    }
    Column::from_atoms(&values).map(Value::Vector).ok_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(source: &str) -> Value {
        literal(&source.split(' ').collect::<Vec<_>>()).unwrap_or_else(|i| panic!("{source}: word {i}"))
    }

    #[test]
    fn every_simple_type_has_a_literal() {
        assert_eq!(read("42"), Value::Long(42));
        assert_eq!(read("5h"), Value::Short(5));
        assert_eq!(read("1 2 3h"), Value::Vector(Column::Shorts(vec![1, 2, 3].into())));
        assert_eq!(read("1.5e"), Value::Real(1.5));
        assert_eq!(read("2e"), Value::Real(2.0));
        assert_eq!(read("1e5"), Value::Float(100_000.0));
        assert_eq!(read("1 2.5"), Value::Vector(Column::Floats(vec![1.0, 2.5].into())));
        assert_eq!(read("2f"), Value::Float(2.0));
        assert_eq!(read("0x2a"), Value::Byte(42));
        assert_eq!(read("0x0102"), Value::Vector(Column::Bytes(vec![1, 2].into())));
        assert_eq!(read("2000.02m"), Value::Month(1));
        assert_eq!(read("2000.01 2000.02m"), Value::Vector(Column::Months(vec![0, 1].into())));
        assert_eq!(read("2000.01.02"), Value::Date(1));
        assert_eq!(read("2000.01.01D00:00:01.5"), Value::Timestamp(1_500_000_000));
        assert_eq!(read("1D02:00:00.000000000"), Value::Timespan(NANOS_PER_DAY + 7_200_000_000_000));
        assert_eq!(read("-0D01:00:00.000000000"), Value::Timespan(-3_600_000_000_000));
        assert_eq!(read("2000.01.02T12:00:00.000"), Value::Datetime(1.5));
        assert_eq!(read("10:30"), Value::Minute(630));
        assert_eq!(read("10:30:15"), Value::Second(37_815));
        assert_eq!(read("10:30:15.250"), Value::Time(37_815_250));
        assert_eq!(read("00:00:01.000000001"), Value::Timespan(1_000_000_001));
        assert_eq!(read("10:00 11:00"), Value::Vector(Column::Minutes(vec![600, 660].into())));
    }

    #[test]
    fn typed_nulls_and_infinities_use_each_types_sentinels() {
        assert_eq!(read("0Nh"), Value::Short(i16::MIN));
        assert_eq!(read("0Wh"), Value::Short(i16::MAX));
        assert_eq!(read("-0Wi"), Value::Int(i32::MIN + 1));
        assert_eq!(read("0Nd"), Value::Date(i32::MIN));
        assert_eq!(read("0Np"), Value::Timestamp(i64::MIN));
        assert_eq!(read("0Ng"), Value::Guid([0; 16]));
        assert!(matches!(read("0n"), Value::Float(f) if f.is_nan()));
        assert!(matches!(read("0Ne"), Value::Real(f) if f.is_nan()));
        assert_eq!(read("1 0N 3h"), Value::Vector(Column::Shorts(vec![1, i16::MIN, 3].into())));
    }

    #[test]
    fn mismatched_words_are_rejected() {
        assert_eq!(literal(&["1h", "2"]), Err(0));
        assert!(literal(&["2026.02.30"]).is_err());
        assert!(literal(&["10:61"]).is_err());
        assert!(literal(&["2000.01.01", "10:00"]).is_err());
        assert!(literal(&["70000h"]).is_err());
        assert!(literal(&["1707.09.22D00:12:43.145224194"]).is_err());
        assert!(literal(&["9223372036854775807D12:34:56"]).is_err());
        assert!(literal(&["9223372036854775807:00:00"]).is_err());
    }
}
