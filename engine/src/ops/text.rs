//! Wildcard and string matching: `like`, `ss` and the search behind
//! `ssr`. Patterns use `*` (any run), `?` (any char) and `[...]` (a set,
//! `^` negating, `a-z` ranges).
use super::{dict, length, nyi, type_err};
use crate::{Column, error::{ErrorKind, QError}, value::Value};

/// One element of a pattern.
#[derive(Clone, Debug)]
enum Unit {
    Char(u8),
    Any,
    Star,
    Set { negate: bool, items: Vec<(u8, u8)> },
}

fn compile(pattern: &[u8]) -> Result<Vec<Unit>, QError> {
    let mut units = Vec::new();
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'*' => units.push(Unit::Star),
            b'?' => units.push(Unit::Any),
            b'[' => {
                let close = pattern[i + 1..].iter().enumerate().position(|(k, &c)| c == b']' && k > 0)
                    .map(|k| i + 1 + k)
                    .ok_or_else(|| QError::with_text(ErrorKind::Other, "["))?;
                let mut body = &pattern[i + 1..close];
                let negate = body.first() == Some(&b'^');
                if negate {
                    body = &body[1..];
                }
                let mut items = Vec::new();
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == b'-' {
                        items.push((body[k], body[k + 2]));
                        k += 3;
                    } else {
                        items.push((body[k], body[k]));
                        k += 1;
                    }
                }
                units.push(Unit::Set { negate, items });
                i = close;
            }
            c => units.push(Unit::Char(c)),
        }
        i += 1;
    }
    Ok(units)
}

fn unit_matches(unit: &Unit, c: u8) -> bool {
    match unit {
        Unit::Char(p) => *p == c,
        Unit::Any => true,
        Unit::Set { negate, items } => items.iter().any(|&(lo, hi)| lo <= c && c <= hi) != *negate,
        Unit::Star => true,
    }
}

/// Split a validated pattern once for the whole argument, including
/// lists and symbol vectors. Literal patterns without `?` or `[...]` use
/// zero-allocation slice & SIMD `memmem` checks.
#[allow(clippy::large_enum_variant, reason = "One stack-local finder serves the entire vector without a heap allocation")]
enum FastGlob<'a> {
    Exact(&'a [u8]),
    PrefixSuffix(&'a [u8], &'a [u8]),
    PrefixMidSuffix {
        prefix: &'a [u8],
        mid: memchr::memmem::Finder<'a>,
        suffix: &'a [u8],
    },
}

impl<'a> FastGlob<'a> {
    fn try_new(pattern: &'a [u8]) -> Option<Result<Self, QError>> {
        if memchr::memchr2(b'[', b'?', pattern).is_some() {
            return None;
        }
        let Some(first) = memchr::memchr(b'*', pattern) else {
            return Some(Ok(Self::Exact(pattern)));
        };
        let rest = &pattern[first + 1..];
        let Some(rel_second) = memchr::memchr(b'*', rest) else {
            return Some(Ok(Self::PrefixSuffix(&pattern[..first], rest)));
        };
        if rel_second == 0 {
            return Some(Err(nyi()));
        }
        let second = first + 1 + rel_second;
        let tail = &pattern[second + 1..];
        if memchr::memchr(b'*', tail).is_some() {
            return Some(Err(nyi()));
        }
        Some(Ok(Self::PrefixMidSuffix {
            prefix: &pattern[..first],
            mid: memchr::memmem::Finder::new(&pattern[first + 1..second]),
            suffix: tail,
        }))
    }

    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, Self::Exact(b""))
    }

    #[inline]
    fn matches(&self, text: &[u8]) -> bool {
        match self {
            Self::Exact(p) => text == *p,
            Self::PrefixSuffix(p, s) => {
                text.len() >= p.len() + s.len() && text.starts_with(p) && text.ends_with(s)
            }
            Self::PrefixMidSuffix { prefix, mid, suffix } => {
                if text.len() < prefix.len() + suffix.len()
                    || !text.starts_with(prefix)
                    || !text.ends_with(suffix)
                {
                    return false;
                }
                let interior = &text[prefix.len()..text.len() - suffix.len()];
                mid.find(interior).is_some()
            }
        }
    }
}

struct Glob<'a> {
    prefix: &'a [Unit],
    suffix: Option<&'a [Unit]>,
    middle: Option<&'a [Unit]>,
    literal: Option<memchr::memmem::Finder<'a>>,
}

impl<'a> Glob<'a> {
    fn new(pattern: &'a [u8], units: &'a [Unit]) -> Self {
        let mut parts = units.split(|u| matches!(u, Unit::Star));
        let prefix = parts.next().unwrap();
        let next = parts.next();
        let last = parts.next();
        let middle = last.and(next);
        /*
         * Only a bracket class collapses multiple pattern bytes into one
         * unit. Without classes the middle has the same raw byte offsets.
         */
        let literal = middle.filter(|m| !m.is_empty() && pattern.len() == units.len()
            && m.iter().all(|u| matches!(u, Unit::Char(_)))).map(|m| {
                let start = prefix.len() + 1;
                memchr::memmem::Finder::new(&pattern[start..start + m.len()])
            });
        Self { prefix, suffix: last.or(next), middle, literal }
    }

    fn is_empty(&self) -> bool { self.prefix.is_empty() && self.suffix.is_none() }

    fn matches(&self, text: &[u8]) -> bool {
        fn fixed(pattern: &[Unit], text: &[u8]) -> bool {
            pattern.len() == text.len() && pattern.iter().zip(text).all(|(u, &b)| unit_matches(u, b))
        }
        let Some(suffix) = self.suffix else { return fixed(self.prefix, text) };
        let start = self.prefix.len();
        if text.len() < start + suffix.len() { return false; }
        let end = text.len() - suffix.len();
        if !fixed(self.prefix, &text[..start]) || !fixed(suffix, &text[end..]) { return false; }
        let Some(middle) = self.middle else { return true };
        let interior = &text[start..end];
        match &self.literal {
            Some(finder) => finder.find(interior).is_some(),
            None => interior.windows(middle.len()).any(|w| fixed(middle, w)),
        }
    }
}

#[cfg(test)]
/// The caller has rejected adjacent stars and patterns with more than
/// two. The ends are anchored and may not overlap.
fn glob(units: &[Unit], text: &[u8]) -> bool {
    fn fixed(pattern: &[Unit], text: &[u8]) -> bool {
        pattern.len() == text.len() && pattern.iter().zip(text).all(|(u, &b)| unit_matches(u, b))
    }
    let mut parts = units.split(|u| matches!(u, Unit::Star));
    let prefix = parts.next().unwrap();
    let Some(next) = parts.next() else { return fixed(prefix, text); };
    let last = parts.next();
    let suffix = last.unwrap_or(next);
    if text.len() < prefix.len() + suffix.len() { return false; }
    let end = text.len() - suffix.len();
    if !fixed(prefix, &text[..prefix.len()]) || !fixed(suffix, &text[end..]) { return false; }
    last.is_none() || text[prefix.len()..end].windows(next.len()).any(|w| fixed(next, w))
}

#[test]
fn anchored_glob_handles_nonoverlap_and_long_near_misses() {
    for (p, t, expected) in [
        ("a*a", "a", false), ("a*a", "aa", true), ("*", "", true),
        ("*a*b", "aaa", false), ("x*[a-b]?*z", "xbbbz", true),
        ("*ab*b", "ab", false), ("ab*", "a", false), ("*c*", "abc", true),
    ] {
        let units = compile(p.as_bytes()).unwrap();
        assert_eq!(glob(&units, t.as_bytes()), expected);
        assert_eq!(Glob::new(p.as_bytes(), &units).matches(t.as_bytes()), expected);
    }
    let units = compile(b"*a*b").unwrap();
    assert!(!glob(&units, &vec![b'a'; 100000]));
    assert!(!Glob::new(b"*a*b", &units).matches(&vec![b'a'; 100000]));
    assert!(!FastGlob::try_new(b"*a*b").unwrap().unwrap().matches(&vec![b'a'; 100000]));
    assert!(FastGlob::try_new(b"**").unwrap().is_err());
    assert!(FastGlob::try_new(b"*a*b*c*").unwrap().is_err());
    for (p, t, expected) in [
        ("*google*", "https://www.google.com/search", true),
        ("*google*", "https://example.org/", false),
        ("*.google.*", "https://mail.google.com/", true),
        ("http://*/*", "http://example.com/path", true),
        ("http://*/*", "https://example.com/path", false),
        ("www.*", "www.example.com", true),
        ("a*a", "a", false),
        ("a*a", "aa", true),
        ("", "", true),
        ("", "x", false),
    ] {
        let fg = FastGlob::try_new(p.as_bytes()).unwrap().unwrap();
        assert_eq!(fg.matches(t.as_bytes()), expected, "pattern={p} text={t}");
    }
}

/// `x like y`.
pub(crate) fn like(x: &Value, y: &Value) -> Result<Value, QError> {
    if matches!(x, Value::Enum(..) | Value::Vector(crate::Column::Enums(..))) {
        return Err(super::type_err());
    }
    let pattern = text_of(y).ok_or_else(type_err)?;
    if let Some(fast) = FastGlob::try_new(pattern) {
        let fast = fast?;
        return like_with(x, y, fast.is_empty(), &|text| fast.matches(text));
    }
    let units = compile(pattern)?;
    let stars = units.iter().filter(|u| matches!(u, Unit::Star)).count();
    if stars > 2 || units.windows(2).any(|w| matches!(w, [Unit::Star, Unit::Star])) {
        return Err(nyi());
    }
    let glob = Glob::new(pattern, &units);
    like_with(x, y, glob.is_empty(), &|text| glob.matches(text))
}

fn like_with(
    x: &Value,
    y: &Value,
    pattern_empty: bool,
    matcher: &(impl Fn(&[u8]) -> bool + Sync),
) -> Result<Value, QError> {
    if matches!(x, Value::Enum(..) | Value::Vector(Column::Enums(..))) {
        return Err(type_err());
    }
    let test = |text: &[u8]| -> Result<bool, QError> {
        if text.is_empty() && !pattern_empty {
            return Err(type_err());
        }
        Ok(matcher(text))
    };
    match x {
        Value::Vector(Column::Chars(text)) => Ok(Value::Bool(test(text)?)),
        Value::Char(c) => Ok(Value::Bool(test(&[*c])?)),
        Value::Symbol(_) | Value::Vector(Column::Symbols(_)) if matches!(y, Value::Char(_)) => Err(type_err()),
        Value::Symbol(s) => Ok(Value::Bool(matcher(s.as_bytes()))),
        Value::Vector(c @ (Column::Symbols(_) | Column::Enums(..))) => {
            let Column::Symbols(v) = c.resolved() else { unreachable!() };
            let threads = crate::pool::query_threads(0);
            let out: Vec<bool> = if threads > 1 && v.len() >= 4096 {
                let parts = crate::pool::map_chunks(v.len(), 64, 4096, threads, |r| {
                    v[r].iter().map(|s| matcher(s.as_bytes())).collect::<Vec<bool>>()
                });
                let mut merged = Vec::with_capacity(v.len());
                for p in parts {
                    merged.extend(p);
                }
                merged
            } else {
                v.iter().map(|s| matcher(s.as_bytes())).collect()
            };
            Ok(Value::Vector(Column::Bools(out.into())))
        }
        Value::List(items) => {
            let results = items.iter().map(|i| like_with(i, y, pattern_empty, matcher)).collect::<Result<Vec<_>, _>>()?;
            Ok(Value::from_items(results))
        }
        Value::Dict(d) => dict(d.keys().clone(), like_with(d.values(), y, pattern_empty, matcher)?),
        _ => Err(type_err()),
    }
}

/// A nonempty fixed-width search. Parse all classes before rejecting stars.
enum Search<'a> {
    Literal(&'a [u8]),
    Pattern(Vec<Unit>),
}

impl<'a> Search<'a> {
    fn new(pattern: &'a [u8]) -> Result<Self, QError> {
        if pattern.is_empty() {
            return Err(length());
        }
        if memchr::memchr3(b'[', b'?', b'*', pattern).is_none() {
            return Ok(Self::Literal(pattern));
        }
        let units = compile(pattern)?;
        if units.iter().any(|u| matches!(u, Unit::Star)) {
            return Err(length());
        }
        Ok(Self::Pattern(units))
    }

    /// Deliver nonoverlapping matches from left to right with their byte widths.
    fn visit(self, text: &[u8], mut emit: impl FnMut(usize, usize)) {
        match self {
            Self::Literal([a]) => literal_matches(text, [*a], emit),
            Self::Literal([a, b]) => literal_matches(text, [*a, *b], emit),
            Self::Literal([a, b, c]) => literal_matches(text, [*a, *b, *c], emit),
            Self::Literal([a, b, c, d]) => literal_matches(text, [*a, *b, *c, *d], emit),
            Self::Literal(bytes) => literal_matches(text, bytes, emit),
            Self::Pattern(units) => {
                let width = units.len();
                let mut i = 0;
                while i + width <= text.len() {
                    if units.iter().zip(&text[i..i + width]).all(|(u, &c)| unit_matches(u, c)) {
                        emit(i, width);
                        i += width;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }
}

/*
 * Reserve the finder for sparse hits. Compare nearby bytes directly so
 * a run of short matches doesn't restart the search for each position.
 * For long patterns, check only the adjacent window to bound rescans.
 */
fn literal_matches(text: &[u8], pattern: impl AsRef<[u8]>, mut emit: impl FnMut(usize, usize)) {
    let bytes = pattern.as_ref();
    let width = bytes.len();
    let finder = memchr::memmem::Finder::new(bytes);
    let mut i = 0;
    while let Some(skip) = finder.find(&text[i..]) {
        i += skip;
        emit(i, width);
        i += width;
        if width < 16 {
            let end = (i + 32).min(text.len() + 1 - width);
            while i < end {
                if text[i] == bytes[0] && text[i..i + width] == *bytes {
                    emit(i, width);
                    i += width;
                } else {
                    i += 1;
                }
            }
        } else {
            while text.get(i) == Some(&bytes[0]) && text[i..].starts_with(bytes) {
                emit(i, width);
                i += width;
            }
        }
    }
}

/// Stage all positions before evaluating any replacement function.
pub(crate) fn search(text: &[u8], pattern: &[u8]) -> Result<Vec<(usize, usize)>, QError> {
    let mut found = Vec::new();
    Search::new(pattern)?.visit(text, |i, width| found.push((i, width)));
    Ok(found)
}

/// A fixed replacement cannot change subsequent matches.
pub(crate) fn replace(text: &[u8], pattern: &[u8], with: &[u8]) -> Result<Value, QError> {
    let search = Search::new(pattern)?;
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    search.visit(text, |i, width| {
        out.extend_from_slice(&text[at..i]);
        out.extend_from_slice(with);
        at = i + width;
    });
    out.extend_from_slice(&text[at..]);
    Ok(chars(out))
}

/// `x ss y`: the positions where `y` occurs in the string `x`.
pub(crate) fn ss(x: &Value, y: &Value) -> Result<Value, QError> {
    let text = text_of(x).ok_or_else(type_err)?;
    let pattern = text_of(y).ok_or_else(type_err)?;
    let mut found = Vec::new();
    Search::new(pattern)?.visit(text, |i, _| found.push(i as i64));
    Ok(longs(found))
}

fn chars(bytes: Vec<u8>) -> Value {
    Value::Vector(Column::Chars(bytes.into()))
}

pub(crate) fn text_of(x: &Value) -> Option<&[u8]> {
    match x {
        Value::Vector(Column::Chars(c)) => Some(c),
        Value::Char(c) => Some(std::slice::from_ref(c)),
        _ => None,
    }
}

/// Byte-level URL_HOST shared by the q and SQL engines. It strips a
/// leading www. from HTTP(S) authorities with a path and leaves unmatched
/// input intact. As in the SQL expression, the path cannot contain LF.
pub(crate) fn url_host_bytes(s: &[u8]) -> &[u8] {
    let Some((host, prefix)) = url_authority(s) else { return s };
    if memchr::memchr(b'\n', &s[prefix.len()..]).is_some() { return s; }
    host
}

/// Return the normalized authority and its exact prefix including the
/// first path slash. Callers still have to rule out a newline in the path.
#[inline]
pub(crate) fn url_authority(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let body = s.strip_prefix(b"https://").or_else(|| s.strip_prefix(b"http://"))?;
    let end = memchr::memchr(b'/', body)?;
    if end == 0 { return None; }
    let name = &body[..end];
    let host = name.strip_prefix(b"www.").filter(|rest| !rest.is_empty()).unwrap_or(name);
    Some((host, &s[..s.len() - body.len() + end + 1]))
}

/// Apply URL_HOST to a symbol domain in encounter order. Batch admission
/// so newly extracted spellings do not take the symbol lock once per row.
pub(crate) fn url_host(x: &Value) -> Result<Value, QError> {
    use crate::sym::Sym;
    match x {
        Value::Symbol(s) => Ok(Value::Symbol(Sym::from_bytes(url_host_bytes(s.as_bytes())))),
        Value::Vector(Column::Symbols(xs)) => {
            let mut out = Vec::with_capacity(xs.len());
            let mut words = Vec::with_capacity(xs.len().min(4096));
            for batch in xs.chunks(4096) {
                words.clear();
                words.extend(batch.iter().map(|s| url_host_bytes(s.as_bytes())));
                Sym::append_interned(&words, &mut out);
            }
            Ok(Value::Vector(Column::Symbols(out.into())))
        }
        Value::Char(_) => Ok(x.clone()),
        Value::Vector(Column::Chars(s)) => Ok(chars(url_host_bytes(s).to_vec())),
        _ => Err(type_err()),
    }
}

/// `upper` and `lower`: ASCII letters of characters, strings and symbols,
/// through lists.
pub(crate) fn case(x: &Value, upper: bool) -> Result<Value, QError> {
    let map = |b: &u8| if upper { b.to_ascii_uppercase() } else { b.to_ascii_lowercase() };
    let symbol = |s: &crate::sym::Sym| crate::sym::Sym::from_bytes(&s.as_bytes().iter().map(map).collect::<Vec<_>>());
    Ok(match x {
        Value::Char(c) => Value::Char(map(c)),
        Value::Vector(Column::Chars(c)) => chars(c.iter().map(map).collect()),
        Value::Symbol(s) => Value::Symbol(symbol(s)),
        Value::Vector(Column::Symbols(v)) => Value::Vector(Column::Symbols(v.iter().map(symbol).collect())),
        Value::List(items) => Value::List(items.iter().map(|i| case(i, upper)).collect::<Result<_, _>>()?),
        Value::Dict(d) => dict(d.keys().clone(), case(d.values(), upper)?)?,
        _ => return Err(type_err()),
    })
}

/// `trim`, `ltrim` and `rtrim`: spaces at either end of strings and
/// symbols; other values are unchanged.
pub(crate) fn trim(x: &Value, left: bool, right: bool) -> Result<Value, QError> {
    let cut = |bytes: &[u8]| -> Vec<u8> {
        let start = if left { bytes.iter().position(|&b| b != b' ').unwrap_or(bytes.len()) } else { 0 };
        let end = if right { bytes.iter().rposition(|&b| b != b' ').map_or(start, |i| i + 1) } else { bytes.len() };
        bytes[start..end.max(start)].to_vec()
    };
    Ok(match x {
        Value::Char(_) => return Err(type_err()),
        Value::Vector(Column::Chars(c)) => chars(cut(c)),
        Value::Symbol(s) => Value::Symbol(crate::sym::Sym::from_bytes(&cut(s.as_bytes()))),
        Value::Vector(Column::Symbols(v)) => Value::Vector(Column::Symbols(v.iter().map(|s| crate::sym::Sym::from_bytes(&cut(s.as_bytes()))).collect())),
        Value::List(items) => Value::List(items.iter().map(|i| match i {
            Value::Char(_) => Ok(i.clone()),
            i => trim(i, left, right),
        }).collect::<Result<_, _>>()?),
        other => other.clone(),
    })
}

/// q's -15! overload hashes byte and character vectors and escapes a character atom.
pub(crate) fn md5(x: &Value) -> Result<Value, QError> {
    use md5::Digest;
    match x {
        Value::Char(c) => {
            // The first digit uses q's arithmetic right shift of the signed byte.
            let prefix = ((i16::from(*c as i8) >> 6) + i16::from(b'0')) as u8;
            Ok(Value::Vector(Column::Chars(vec![b'\\', prefix, b'0' + ((c >> 3) & 7), b'0' + (c & 7)].into())))
        }
        Value::Vector(Column::Chars(bytes) | Column::Bytes(bytes)) => {
            Ok(Value::Vector(Column::Bytes(md5::Md5::digest(bytes.as_ref()).to_vec().into())))
        }
        _ => Err(type_err()),
    }
}

/// `.Q.sha1` of a string.
pub(crate) fn sha1(x: &Value) -> Result<Value, QError> {
    use sha1::Digest;
    let bytes = text_of(x).ok_or_else(type_err)?;
    Ok(Value::Vector(Column::Bytes(sha1::Sha1::digest(bytes).to_vec().into())))
}

/// The big-endian bytes of a fixed-width atom.
fn atom_bytes(y: &Value) -> Option<Vec<u8>> {
    Some(match y {
        Value::Short(n) => n.to_be_bytes().to_vec(),
        Value::Int(n) | Value::Month(n) | Value::Date(n) | Value::Minute(n) | Value::Second(n) | Value::Time(n) => n.to_be_bytes().to_vec(),
        Value::Long(n) | Value::Timestamp(n) | Value::Timespan(n) => n.to_be_bytes().to_vec(),
        Value::Real(f) => f.to_be_bytes().to_vec(),
        Value::Float(f) | Value::Datetime(f) => f.to_be_bytes().to_vec(),
        Value::Char(c) => vec![*c],
        Value::Bool(b) => vec![u8::from(*b)],
        _ => return None,
    })
}

/// Digits of `y` in the mixed radix `bases`, the most significant first; a
/// base of 0 takes all that remains.
fn radix_digits(bases: &[i64], mut y: i64) -> Vec<i64> {
    let mut digits = vec![0; bases.len()];
    for (i, &b) in bases.iter().enumerate().rev() {
        if b == 0 {
            digits[i] = y;
            y = 0;
        } else {
            digits[i] = y.wrapping_rem_euclid(b);
            y = y.wrapping_div_euclid(b);
        }
    }
    digits
}

/// Digits of `y` in base `b`, as many as `|y|` needs.
fn base_digits(b: i64, y: i64) -> Result<Vec<i64>, QError> {
    /*
     * Scalar width needs strict progress. Mixed radix has a fixed
     * width and can still use zero to absorb the remaining digits.
     */
    if y != 0 && b.unsigned_abs() < 2 { return Err(super::domain()); }
    let mut n = 0;
    let mut m = y.unsigned_abs();
    while m > 0 {
        m /= b.unsigned_abs();
        n += 1;
    }
    Ok(radix_digits(&[b; 64][..n], y))
}

fn longs(v: Vec<i64>) -> Value {
    Value::Vector(Column::Longs(v.into()))
}

/// `x vs y`: split a string at a delimiter, a symbol at dots or a path at
/// its last slash, a number into digits of a base or radix, or an atom
/// into its bytes or bits.
pub(crate) fn vs(x: &Value, y: &Value) -> Result<Value, QError> {
    match x {
        Value::Char(_) | Value::Vector(Column::Chars(_)) => {
            let delimiter = text_of(x).expect("text");
            if delimiter.is_empty() {
                return Err(length());
            }
            let Value::Vector(Column::Chars(text)) = y else { return Err(type_err()) };
            let mut parts = Vec::new();
            let mut start = 0;
            Search::Literal(delimiter).visit(text, |i, width| {
                parts.push(chars(if i == start { Vec::new() } else { text[start..i].to_vec() }));
                start = i + width;
            });
            parts.push(chars(text[start..].to_vec()));
            Ok(Value::List(parts.into()))
        }
        Value::Symbol(s) if s.is_empty() => match y {
            Value::Symbol(path) if path.starts_with_byte(b':') => {
                let bytes = path.as_bytes();
                Ok(match bytes.iter().rposition(|&b| b == b'/') {
                    Some(i) => Value::Vector(Column::Symbols(vec![
                        crate::sym::Sym::from_bytes(&bytes[..i]), crate::sym::Sym::from_bytes(&bytes[i + 1..]),
                    ].into())),
                    None => Value::Vector(Column::Symbols(vec![*path].into())),
                })
            }
            Value::Symbol(name) => Ok(Value::Vector(Column::Symbols(
                name.as_bytes().split(|&b| b == b'.').map(crate::sym::Sym::from_bytes).collect(),
            ))),
            Value::Vector(Column::Chars(_)) => Ok(Value::List(vec![y.clone()].into())),
            _ => Err(type_err()),
        },
        Value::Byte(0) => {
            if matches!(y, Value::Byte(_)) {
                return Err(type_err());
            }
            Ok(Value::Vector(Column::Bytes(atom_bytes(y).ok_or_else(type_err)?.into())))
        }
        Value::Bool(false) => {
            if matches!(y, Value::Byte(_) | Value::Bool(_)) {
                return Err(type_err());
            }
            let bytes = atom_bytes(y).ok_or_else(type_err)?;
            Ok(Value::Vector(Column::Bools(bytes.iter().flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 == 1)).collect())))
        }
        base => {
            let as_long = |v: &Value| super::as_long(v);
            if as_long(base).is_none() && !matches!(base, Value::Vector(c) if super::num::is_int(c.type_code())) {
                return Err(type_err());
            }
            let bases = match base {
                Value::Vector(c) => Some((0..c.len()).map(|i| as_long(&c.item(i)).unwrap_or(0)).collect::<Vec<_>>()),
                _ => None,
            };
            let digits_of = |n| match &bases {
                Some(bases) => Ok(radix_digits(bases, n)),
                None => base_digits(as_long(base).ok_or_else(type_err)?, n),
            };
            match y {
                Value::Vector(c) if super::num::is_int(c.type_code()) => {
                    let numbers: Vec<i64> = (0..c.len()).map(|i| as_long(&c.item(i)).unwrap_or(0)).collect();
                    let columns: Vec<Vec<i64>> = numbers.iter().map(|&n| digits_of(n)).collect::<Result<_, _>>()?;
                    let width = columns.iter().map(Vec::len).max().unwrap_or(0);
                    let padded: Vec<Vec<i64>> = columns.into_iter().zip(&numbers)
                        .map(|(d, &n)| if d.len() < width { let mut p = d; let mut lead = vec![if n < 0 { 1 } else { 0 }; width - p.len()]; lead.append(&mut p); lead } else { d })
                        .collect();
                    Ok(Value::List((0..width).map(|row| longs(padded.iter().map(|d| d[row]).collect())).collect()))
                }
                y => Ok(longs(digits_of(as_long(y).ok_or_else(type_err)?)?)),
            }
        }
    }
}

/// Check every part before allocating the final byte buffer.
fn join_text<T>(
    parts: &[T],
    delimiter: &[u8],
    bytes: impl Fn(&T) -> Option<&[u8]>,
) -> Result<Vec<u8>, QError> {
    let mut total = parts.len().saturating_sub(1).checked_mul(delimiter.len());
    for part in parts {
        let data = bytes(part).ok_or_else(type_err)?;
        total = total.and_then(|n| n.checked_add(data.len()));
    }
    let mut joined = Vec::new();
    joined.try_reserve_exact(total.ok_or_else(super::limit)?).map_err(|_| super::limit())?;
    for (i, part) in parts.iter().enumerate() {
        if i != 0 {
            joined.extend_from_slice(delimiter);
        }
        joined.extend_from_slice(bytes(part).ok_or_else(type_err)?);
    }
    Ok(joined)
}

/// `x sv y`: join strings with a delimiter, symbols with dots or a path
/// with slashes, digits in a base or radix, or bytes or bits into a number.
pub(crate) fn sv(x: &Value, y: &Value) -> Result<Value, QError> {
    match x {
        Value::Char(_) | Value::Vector(Column::Chars(_)) => {
            let delimiter = text_of(x).expect("text");
            let Value::List(items) = y else { return Err(type_err()) };
            let joined = join_text(items, delimiter, |part| match part {
                Value::Vector(Column::Chars(bytes)) => Some(bytes),
                _ => None,
            })?;
            Ok(chars(joined))
        }
        Value::Symbol(s) if s.is_empty() => match y {
            Value::Vector(Column::Symbols(v)) if !v.is_empty() => {
                let file = v[0].starts_with_byte(b':');
                let joined = join_text(v, if file { b"/" } else { b"." }, |sym| Some(sym.as_bytes()))?;
                Ok(Value::Symbol(crate::sym::Sym::from_bytes(&joined)))
            }
            Value::List(items) if items.is_empty() => Ok(chars(Vec::new())),
            _ => Err(type_err()),
        },
        Value::Byte(0) => {
            let Value::Vector(Column::Bytes(b)) = y else { return Err(type_err()) };
            number_of(b)
        }
        Value::Bool(false) => {
            let Value::Vector(Column::Bools(bits)) = y else { return Err(type_err()) };
            if !bits.len().is_multiple_of(8) || bits.len() < 16 {
                return Err(length());
            }
            let bytes: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0u8, |a, &b| a << 1 | u8::from(b))).collect();
            number_of(&bytes)
        }
        base => {
            let digits: Vec<i64> = match y {
                Value::Vector(c) if super::num::is_int(c.type_code()) => (0..c.len()).map(|i| super::as_long(&c.item(i)).unwrap_or(0)).collect(),
                _ => return Err(type_err()),
            };
            let bases: Vec<i64> = match base {
                Value::Vector(c) if super::num::is_int(c.type_code()) => (0..c.len()).map(|i| super::as_long(&c.item(i)).unwrap_or(0)).collect(),
                b => vec![super::as_long(b).ok_or_else(type_err)?; digits.len()],
            };
            if bases.len() != digits.len() {
                return Err(length());
            }
            Ok(Value::Long(digits.iter().zip(&bases).fold(0i64, |acc, (&d, &b)| acc.wrapping_mul(b).wrapping_add(d))))
        }
    }
}

/// A number from its big-endian bytes: 2 a short, 4 an int, 8 a long.
fn number_of(bytes: &[u8]) -> Result<Value, QError> {
    Ok(match bytes.len() {
        2 => Value::Short(i16::from_be_bytes(bytes.try_into().expect("2"))),
        4 => Value::Int(i32::from_be_bytes(bytes.try_into().expect("4"))),
        8 => Value::Long(i64::from_be_bytes(bytes.try_into().expect("8"))),
        _ => return Err(type_err()),
    })
}

/// Format one q CSV field. Embedded quotes are doubled only when the field
/// needs enclosing quotes. Preserve all bytes, including NUL and non-UTF-8.
pub(crate) fn csv_field(value: &Value) -> Result<Value, QError> {
    let Value::Vector(Column::Chars(bytes)) = value else { return Err(type_err()); };
    if bytes.first() != Some(&b'"') && !bytes.contains(&b',') && !bytes.contains(&b'\n') {
        return Ok(value.clone());
    }
    let mut field = Vec::with_capacity(bytes.len() + 2);
    field.push(b'"');
    for &byte in bytes.iter() {
        field.push(byte);
        if byte == b'"' { field.push(byte); }
    }
    field.push(b'"');
    Ok(Value::Vector(Column::Chars(field.into())))
}

#[test]
fn scalar_radices_require_progress_but_fixed_positions_do_not() {
    for base in -1..=1 {
        assert!(base_digits(base, 1).is_err());
        assert!(base_digits(base, 0).unwrap().is_empty());
    }
    assert_eq!(base_digits(2, i64::MIN).unwrap().len(), 64);
    assert_eq!(radix_digits(&[0, -1], i64::MIN), [i64::MIN, 0]);
    assert_eq!(radix_digits(&[0, 10], 123), [12, 3]);
}

#[test]
fn literal_interiors_match_the_window_search_without_crossing_anchors() {
    fn binary(n: usize, bits: usize) -> Vec<u8> {
        (0..n).map(|i| b'a' + ((bits >> i) & 1) as u8).collect()
    }
    let check = |pattern: &[u8], text: &[u8]| {
        let expected = glob(&compile(pattern).unwrap(), text);
        let x = Value::Symbol(crate::Sym::from_bytes(text));
        let y = Value::Vector(Column::Chars(pattern.to_vec().into()));
        assert_eq!(like(&x, &y).unwrap(), Value::Bool(expected), "{pattern:?} on {text:?}");
    };
    for n in 0..=6 {
        for t in 0..1 << n {
            let text = binary(n, t);
            for m in 1..=4 {
                for p in 0..1 << m {
                    let needle = binary(m, p);
                    for (left, right) in [(b"*".as_slice(), b"*".as_slice()), (b"a*", b"*b"), (b"?*", b"*?")] {
                        check(&[left, &needle, right].concat(), &text);
                    }
                }
            }
        }
    }
    for n in [15, 16, 17, 31, 32, 33, 64, 511, 4096] {
        let mut needle = vec![b'a'; n];
        needle[n-1] = 0xff;
        let mut text = vec![b'a'; n * 2];
        for (start, end) in [(b"*".as_slice(), b"*".as_slice()), (b"a*", b"*a"), (b"[a]*", b"*?")] {
            let pattern = [start, &needle, end].concat();
            for at in [0, n-1, n, 2*n-2, 2*n-1] {
                text[at] = 0xff;
                check(&pattern, &text);
                text[at] = b'a';
            }
        }
    }
}

#[test]
fn literal_search_preserves_width_nonoverlap_and_pattern_errors() {
    for n in [1, 2, 15, 16, 17, 127, 256, 4096] {
        let pattern = vec![0xfe; n];
        let mut text = vec![0xfe; 3 * n];
        text[0] = 0;
        assert_eq!(search(&text, &pattern).unwrap(), [(1, n), (1 + n, n)]);
        assert!(search(&text[..n], &pattern).unwrap().is_empty());
    }
    let pattern = b"abc\0def]ghi\\jkl\xff";
    assert_eq!(search(pattern, pattern).unwrap(), [(0, pattern.len())]);
    assert_eq!(search(b"0123456789abcdef", b"0123456789[a-z]?cdef").unwrap(), [(0, 16)]);
    for pattern in [b"".as_slice(), b"*", b"0123456789abcdef*"] {
        assert_eq!(search(b"", pattern).unwrap_err().kind(), ErrorKind::Length);
    }
    for pattern in [b"*[".as_slice(), b"0123456789abcdef[", b"0123456789abcdef*["] {
        assert_eq!(search(b"", pattern).unwrap_err().text(), "[");
    }
}

#[test]
fn borrowed_text_preserves_atom_vector_and_type_boundaries() {
    let atom = Value::Char(0xff);
    let one = chars(vec![0xff]);
    let input = chars(vec![0, 0xff, 0xff, 0]);
    for value in [&atom, &one] {
        assert_eq!(ss(&input, value).unwrap(), longs(vec![1, 2]));
        assert_eq!(ss(value, value).unwrap(), longs(vec![0]));
        assert_eq!(sha1(value).unwrap(), sha1(&one).unwrap());
        assert_eq!(vs(value, &input).unwrap(), vs(&one, &input).unwrap());
    }
    let symbol = Value::Symbol(crate::sym::Sym::from_bytes(&[0xff]));
    assert_eq!(like(&symbol, &atom).unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(like(&symbol, &one).unwrap(), Value::Bool(true));
    assert_eq!(ss(&symbol, &one).unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(ss(&one, &symbol).unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(sha1(&symbol).unwrap_err().kind(), ErrorKind::Type);
}

#[test]
fn search_offsets_agree_with_validated_nonoverlapping_windows() {
    for n in [0, 1, 7, 16, 31, 32, 63, 64, 129, 512] {
        let input: Vec<u8> = b"aaaaaaaabab[.\0\xff".iter().copied().cycle().take(n).collect();
        let text = chars(input.clone());
        for pattern in [
            b"a".as_slice(), b"aa", b"aaa", b"ab", b"\0\xff", b"z", b"[[]", b"?",
            b"[a-b]?", b"[^b]a", b"aaaaaaaabab[[]", b"aaaaaaaabab[[]..\0\xff",
        ] {
            let units = compile(pattern).unwrap();
            let width = units.len();
            let mut end = 0;
            let mut expected = Vec::new();
            for (i, window) in input.windows(width).enumerate() {
                if i >= end && units.iter().zip(window).all(|(u, &b)| unit_matches(u, b)) {
                    expected.push(i as i64);
                    end = i + width;
                }
            }
            assert_eq!(ss(&text, &chars(pattern.to_vec())).unwrap(), longs(expected));
        }
    }
    for width in [1, 2, 3, 4, 5, 15, 16, 17, 31, 32, 33, 65] {
        let mut pattern = vec![b'a'; width];
        pattern[width - 1] = 0xff;
        let mut input = Vec::new();
        let mut offsets = Vec::new();
        for gap in [0, 0, 1, 31, 32, 33, 1, 127] {
            input.extend(std::iter::repeat_n(b'a', gap));
            offsets.push(input.len() as i64);
            input.extend_from_slice(&pattern);
        }
        input.extend_from_slice(&pattern[..width - 1]);
        assert_eq!(ss(&chars(input), &chars(pattern)).unwrap(), longs(offsets));
    }
}

#[test]
fn split_preserves_literal_delimiters_and_empty_pieces() {
    for sep in [
        b".".as_slice(), b"??", b"*", b"[a-z]", b"aa", b"\0\xff", b"0123456789abcdef",
    ] {
        let t = [sep, b"x", sep, sep, b"y", sep].concat();
        let parts = vs(&chars(sep.to_vec()), &chars(t)).unwrap();
        let expected = [b"".as_slice(), b"x", b"", b"y", b""].map(|s| chars(s.to_vec()));
        assert_eq!(parts, Value::List(expected.to_vec().into()));
    }
    let parts = vs(&chars(b"aa".to_vec()), &chars(b"aaaaa".to_vec())).unwrap();
    assert_eq!(parts, Value::List(vec![chars(vec![]), chars(vec![]), chars(vec![b'a'])].into()));
    assert_eq!(vs(&chars(vec![]), &Value::Long(1)).unwrap_err().kind(), ErrorKind::Length);
    assert_eq!(vs(&Value::Char(b'x'), &Value::Char(b'x')).unwrap_err().kind(), ErrorKind::Type);
}

#[test]
fn join_preserves_symbol_separator_and_vector_only_parts() {
    use crate::sym::Sym;
    let empty = Value::Symbol(Sym::from_bytes(b""));
    for (first, expected) in [
        (b":file".as_slice(), b":file//b\xff".as_slice()),
        (b"file", b"file..b\xff"),
    ] {
        let parts = [first, b"", b"b\xff"].map(Sym::from_bytes);
        let input = Value::Vector(Column::Symbols(parts.to_vec().into()));
        assert_eq!(sv(&empty, &input).unwrap(), Value::Symbol(Sym::from_bytes(expected)));
    }
    let sep = chars(vec![0, 0xff]);
    let mut parts = vec![chars(vec![]), chars(vec![b'a']), chars(vec![])];
    let input = Value::List(parts.clone().into());
    assert_eq!(sv(&sep, &input).unwrap(), chars(vec![0, 0xff, b'a', 0, 0xff]));
    assert_eq!(sv(&chars(vec![]), &input).unwrap(), chars(vec![b'a']));
    parts.push(Value::Char(b'a'));
    assert_eq!(sv(&sep, &Value::List(parts.into())).unwrap_err().kind(), ErrorKind::Type);
}
