//! Scalar helpers and byte alphabets in the .Q namespace.
use super::{as_long, domain, limit, num, type_err};
use crate::{Column, QError, Sym, Value};
use std::sync::LazyLock;

/// q runtime release used by the pinned compatibility catalog.
pub(crate) const Q_VERSION: f64 = 4.1;
pub(crate) const Q_RELEASE_DATE: i32 = crate::value::days_from_civil(2026, 10, 23) as i32;
pub(crate) const TYPES: &[u8] = b" bg xhijefcspmdznuvts";
pub(crate) const NAMES: &[&str] = &["a", "A", "n", "nA", "an", "b6", "t", "res", "M", "fps", "ld", "l", "k", "K", "en", "ajf0"];
pub(crate) const RESERVED: &str = "abs acos asin atan avg bin binr by cor cos cov delete dev div do enlist exec exit exp from getenv hopen if in insert last like log max min prd select setenv sin sqrt ss sum tan update var wavg while within wsum xexp";
static CONSTANTS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let strings: &[&[u8]] = &[
        b"abcdefghijklmnopqrstuvwxyz", b"ABCDEFGHIJKLMNOPQRSTUVWXYZ", b"0123456789",
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789",
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/", TYPES,
    ];
    let mut constants: Vec<_> = strings.iter().map(|s| Value::Vector(Column::Chars(s.to_vec().into()))).collect();

    constants.push(super::symbols(RESERVED.split_ascii_whitespace().map(Sym::new)));
    constants.push(Value::Long(i64::MAX));
    constants.push(Value::Projection(std::sync::Arc::new(crate::value::Projection {
        function: Value::Function(crate::Builtin::QFpn), args: vec![None, None, Some(Value::Long(131000))],
    })));
    constants.push(Value::Projection(std::sync::Arc::new(crate::value::Projection {
        function: Value::Function(crate::Builtin::Dict), args: vec![Some(Value::Long(-39))],
    })));
    constants.push(Value::Projection(std::sync::Arc::new(crate::value::Projection {
        function: Value::Function(crate::Builtin::QLo), args: vec![None, Some(Value::Bool(true)), Some(Value::Bool(true))],
    })));
    constants.extend([Value::Float(Q_VERSION), Value::Date(Q_RELEASE_DATE)]);
    let syntax = crate::parse::parse_lambda("{[dir;tab;domain].Q.ens[dir;tab;domain]}", crate::Mode::Q)
        .expect("valid .Q.en adapter");
    let function = Value::Lambda(std::sync::Arc::new(crate::value::Lambda { syntax, namespace: ".".into() }));
    constants.push(Value::Projection(std::sync::Arc::new(crate::value::Projection {
        function, args: vec![None, None, Some(Value::Symbol(Sym::new("sym")))],
    })));
    constants.push(Value::Function(crate::Builtin::QAjf0));
    constants
});

pub(crate) fn constant(name: &str) -> Option<Value> {
    let name = name.strip_prefix(".Q.")?;
    NAMES.iter().position(|&n| n == name).map(|i| CONSTANTS[i].clone())
}

/// Parse argv while keeping each argument as its original byte string.
pub(crate) fn command_options(argv: &Value) -> Result<(Value, Value), QError> {
    let Value::List(args) = argv else { return Err(type_err()); };
    let mut keys = Vec::new();
    let mut groups: Vec<Vec<Value>> = Vec::new();
    let mut positional = Vec::new();
    for arg in args.iter() {
        let Value::Vector(Column::Chars(bytes)) = arg else { return Err(type_err()); };
        if let Some(key) = bytes.strip_prefix(b"-") {
            keys.push(Sym::from_bytes(key));
            groups.push(Vec::new());
        } else if let Some(group) = groups.last_mut() {
            group.push(arg.clone());
        } else {
            positional.push(arg.clone());
        }
    }
    let keys = if keys.is_empty() { Value::List(Vec::new().into()) } else { super::symbols(keys) };
    let values = groups.into_iter().map(|mut group| {
        if group.len() == 1 { group.pop().unwrap() } else { Value::List(group.into()) }
    }).collect();
    Ok((super::dict(keys, Value::List(values))?, Value::List(positional.into())))
}

/// Convert command-line values using the type of the corresponding default.
pub(crate) fn command_defaults(defaults: &Value, options: &Value) -> Result<Value, QError> {
    let (Value::Dict(defaults), Value::Dict(options)) = (defaults, options) else { return Err(type_err()); };
    let Value::Vector(Column::Symbols(keys)) = defaults.keys() else { return Err(type_err()); };
    let mut supplied = std::collections::HashMap::new();
    for i in 0..options.keys().count() {
        let Some(Value::Symbol(key)) = options.keys().item(i) else { return Err(type_err()); };
        supplied.entry(key).or_insert(i);
    }
    let mut values = Vec::with_capacity(keys.len());
    for (i,key) in keys.iter().enumerate() {
        let default = defaults.values().item(i).ok_or_else(type_err)?;
        if !(-19..=-1).contains(&default.type_code()) { return Err(type_err()); }
        let value = match supplied.get(key) {
            Some(&pos) => {
                let raw = options.values().item(pos).ok_or_else(type_err)?;
                let letter = TYPES[default.type_code().unsigned_abs() as usize].to_ascii_uppercase();
                super::cast::cast(&Value::Char(letter), &raw)?
            }
            None => default,
        };
        values.push(value);
    }
    super::dict(defaults.keys().clone(), Value::from_items(values))
}

pub(crate) fn ty(x: &Value) -> Value {
    let letter = |t: i16| TYPES.get(t.unsigned_abs() as usize).copied().unwrap_or(b' ');
    let t = x.type_code();
    let code = match x {
        Value::List(items) if !items.is_empty() => {
            let child = items[0].type_code().abs();
            if items.iter().all(|v| v.type_code().abs() == child) {
                letter(child).to_ascii_uppercase()
            } else { b' ' }
        }
        _ if t < 0 => letter(t).to_ascii_uppercase(),
        _ => letter(t),
    };
    Value::Char(code)
}

pub(crate) fn id(x: &Value) -> Result<Value, QError> {
    let clean = |sym: Sym| {
        let mut bytes: Vec<u8> = sym.as_bytes().iter().copied()
            .filter(|b| b.is_ascii_alphanumeric() || *b == b'_').collect();
        if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
            bytes.insert(0, b'a');
        }
        Sym::from_bytes(&bytes)
    };
    let mut seen = std::collections::HashSet::new();
    let mut suffixes = std::collections::HashMap::<String,usize>::new();
    let mut column_name = |s: Sym| {
        let mut base = clean(s).to_string();
        if crate::Builtin::from_name(&base).is_some() || RESERVED.split_ascii_whitespace().any(|n| n == base) {
            base.push('1');
        }
        let mut name = base.clone();
        let suffix = suffixes.entry(base.clone()).or_default();
        while !seen.insert(name.clone()) {
            *suffix += 1;
            name = format!("{base}{suffix}");
        }
        name
    };
    match x {
        Value::Symbol(s) => Ok(Value::Symbol(clean(*s))),
        Value::Vector(Column::Symbols(s)) => Ok(Value::Vector(Column::Symbols(s.iter().copied().map(clean).collect()))),
        Value::Table(t) => {
            let columns = t.columns().iter().map(|(n,c)| (column_name(Sym::from_name_key(n)),c.clone())).collect();
            let renamed = crate::Table::new(columns).map_err(|_| type_err())?.with_attr(t.attr());
            Ok(Value::Table(std::sync::Arc::new(renamed)))
        }
        Value::Dict(d) if d.is_keyed_table() => {
            let Value::Table(keys) = d.keys() else { unreachable!() };
            id(&x.key_columns(0)?)?.key_columns(keys.columns().len() as i64)
        }
        Value::Dict(d) => {
            let Value::Vector(Column::Symbols(keys)) = d.keys() else { return Err(type_err()); };
            let names=keys.iter().copied().map(|k| Sym::new(&column_name(k)));
            super::dict(super::symbols(names),d.values().clone())
        }
        _ => Err(type_err()),
    }
}

/// Internal -27! accepts (precision; numeric atom or simple vector).
pub(crate) fn format_pair(pair: &Value) -> Result<Value, QError> {
    if !matches!(pair, Value::List(_) | Value::Vector(_)) { return Err(type_err()); }
    if pair.count() != 2 { return Err(super::length()); }
    let places = pair.item(0).ok_or_else(type_err)?;
    let value = pair.item(1).ok_or_else(type_err)?;
    if let Value::Vector(column) = &value {
        if !matches!(column.type_code(), 1 | 4..=9) { return Err(type_err()); }
        let n = as_long(&places).ok_or_else(type_err)?;
        if n < 0 { return Err(domain()); }
        if n > 308 { return Err(limit()); }
        (0..column.len()).map(|i| fixed(None, &places, &column.item(i))).collect::<Result<_, _>>().map(Value::List)
    } else {
        fixed(None, &places, &value)
    }
}

pub(crate) fn fixed(width: Option<&Value>, places: &Value, x: &Value) -> Result<Value, QError> {
    let nonnegative = |v: &Value| usize::try_from(as_long(v).ok_or_else(type_err)?).map_err(|_| domain());
    let places = nonnegative(places)?;
    let width = width.map(nonnegative).transpose()?;
    if places > 308 || width.is_some_and(|w| w > i32::MAX as usize) { return Err(limit()); }
    let atom = Column::singleton(x).filter(|c| matches!(c.type_code(), 1 | 4..=9)).ok_or_else(type_err)?;
    let f = num::floats(&atom).ok_or_else(type_err)?[0];
    let s = if f.is_nan() {
        String::new()
    } else if f.is_infinite() {
        if f.is_sign_negative() { "-0w".into() } else { "0w".into() }
    } else if f.abs() >= 1e16 {
        crate::value::format_g(f, 15)
    } else {
        // Scale before rounding, matching q's half-away-from-zero behavior.
        let scale = 10f64.powi(places as i32);
        let scaled = f * scale;
        let rounded = if scaled.is_finite() { scaled.round() / scale } else { f };
        let mut s = format!("{rounded:.places$}");
        if places == 0 { s.push('.'); }
        s
    };
    let bytes = if let Some(width) = width {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(width).map_err(|_| limit())?;
        if s.len() > width {
            bytes.resize(width, b'*');
        } else {
            bytes.resize(width - s.len(), b' ');
            bytes.extend_from_slice(s.as_bytes());
        }
        bytes
    } else { s.into_bytes() };
    Ok(Value::Vector(Column::Chars(bytes.into())))
}

/// Join components without resolving them through the server filesystem.
/// A file symbol uses OS-style slashes and a namespace symbol uses dots.
pub(crate) fn path(base: &Value, parts: &[Value]) -> Result<Value, QError> {
    let Value::Symbol(root) = base else { return Err(type_err()); };
    let separator = if root.starts_with_byte(b':') { b'/' } else { b'.' };
    fn append(dst: &mut Vec<u8>, sep: u8, value: &Value) -> Result<(), QError> {
        let bytes = match value {
            Value::Symbol(sym) => sym.as_bytes(),
            Value::Char(c) => std::slice::from_ref(c),
            Value::Vector(Column::Chars(bytes)) => bytes,
            Value::List(items) => {
                for part in items { append(dst, sep, part)?; }
                return Ok(());
            }
            Value::Vector(col) => {
                for i in 0..col.len() { append(dst, sep, &col.item(i))?; }
                return Ok(());
            }
            atom if atom.is_atom() => {
                let text = atom.to_string();
                return append(dst, sep, &Value::Vector(Column::Chars(text.into_bytes().into())));
            }
            _ => return Err(type_err()),
        };
        if !dst.is_empty() && dst.last() != Some(&sep) { dst.push(sep); }
        dst.extend_from_slice(bytes);
        Ok(())
    }
    let mut dst = root.as_bytes().to_vec();
    for part in parts { append(&mut dst, separator, part)?; }
    Ok(Value::Symbol(Sym::from_bytes(&dst)))
}

pub(crate) fn base64(v: &Value, encode: bool) -> Result<Value, QError> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let bool_bytes;
    let data: &[u8] = match v {
        Value::Vector(Column::Chars(bytes) | Column::Bytes(bytes)) => bytes,
        Value::Vector(Column::Bools(values)) => {
            bool_bytes = values.iter().copied().map(u8::from).collect::<Vec<_>>();
            &bool_bytes
        }
        _ => return Err(type_err()),
    };
    if encode {
        Ok(Value::Vector(Column::Chars(STANDARD.encode(data).into_bytes().into())))
    } else {
        let bytes = STANDARD.decode(data).map_err(|_| domain())?;
        Ok(Value::Vector(Column::Bytes(bytes.into())))
    }
}

pub(crate) fn identifier(v: &Value, binhex: bool, decode_number: bool) -> Result<Value, QError> {
    let (alphabet, width): (&[u8], usize) = if binhex {
        (b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/", 10)
    } else {
        (b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ", 12)
    };
    let radix = alphabet.len() as i64;
    if decode_number {
        let mut number = as_long(v).ok_or_else(type_err)?;
        let mut spelling = vec![0; width];
        for byte in spelling.iter_mut().rev() {
            *byte = alphabet[number.rem_euclid(radix) as usize];
            number = number.div_euclid(radix);
        }
        Ok(Value::Vector(Column::Chars(spelling.into())))
    } else {
        let Value::Vector(Column::Chars(text)) = v else { return Err(type_err()); };
        if text.len() > width { return Err(domain()); }
        let mut number = 0;
        for &c in text.iter() {
            let digit = alphabet.iter().position(|&x| x == c).ok_or_else(domain)?;
            number = number * radix + digit as i64;
        }
        Ok(Value::Long(number))
    }
}
