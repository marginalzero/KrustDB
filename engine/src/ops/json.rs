//! q JSON conversion. Object member order and repeated keys are observable.
use super::{dict, symbols, type_err};
use crate::{Column, QError, Sym, Table, Value, value};
use std::io::Write;

const MAX_DEPTH: usize = 256;
fn depth_check(depth: usize) -> Result<(), QError> {
    if depth > MAX_DEPTH {
        return Err(QError::from_text("stack"));
    }
    Ok(())
}

pub(super) fn quote(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &b in bytes {
        match b {
            b'"' | b'\\' => out.extend([b'\\', b]),
            8 => out.extend(br"\b"),
            12 => out.extend(br"\f"),
            b'\t' => out.extend(br"\t"),
            b'\n' => out.extend(br"\n"),
            b'\r' => out.extend(br"\r"),
            0..=31 => write!(out, "\\u{b:04x}").expect("memory buffer"),
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

struct Writer {
    out: Vec<u8>,
    digits: usize,
    null_inf: bool,
}
impl Writer {
    fn table(&mut self, t: &Table, values: Option<&Table>, depth: usize) -> Result<(), QError> {
        self.out.push(b'[');
        /*
         * Keep ranges into the already-emitted first row. Quote lazily so
         * a failing cell cannot intern later field names ahead of time.
         */
        let mut names = Vec::new();
        for row in 0..t.row_count() {
            if row > 0 {
                self.out.push(b',');
            }
            self.out.push(b'{');
            for (i, (key, col)) in t
                .columns()
                .iter()
                .chain(values.into_iter().flat_map(Table::columns))
                .enumerate()
            {
                if i > 0 {
                    self.out.push(b',');
                }
                if row == 0 {
                    let start = self.out.len();
                    quote(&mut self.out, Sym::from_name_key(key).as_bytes());
                    self.out.push(b':');
                    if t.row_count() > 1 { names.push(start..self.out.len()); }
                } else {
                    self.out.extend_from_within(names[i].clone());
                }
                self.value(&col.item(row), depth + 1)?;
            }
            self.out.push(b'}');
        }
        self.out.push(b']');
        Ok(())
    }

    fn float(&mut self, f: f64) {
        if f.is_nan() || (f.is_infinite() && self.null_inf) {
            self.out.extend(b"null");
        } else if f.is_infinite() {
            self.out.extend(if f > 0. { &b"inf"[..] } else { b"-inf" });
        } else if f == 0. && f.is_sign_negative() {
            self.out.extend(b"-0");
        } else {
            self.out.extend(value::format_g(f, self.digits).bytes());
        }
    }

    fn value(&mut self, x: &Value, depth: usize) -> Result<(), QError> {
        depth_check(depth)?;
        match x {
            Value::Table(t) => self.table(t, None, depth)?,
            Value::Dict(d) => {
                if let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) {
                    return self.table(k, Some(v), depth);
                }
                self.out.push(b'{');
                for i in 0..d.count() {
                    if i != 0 {
                        self.out.push(b',');
                    }
                    let k = d.keys().item(i).ok_or_else(type_err)?;
                    match &k {
                        Value::Symbol(s) => quote(&mut self.out, s.as_bytes()),
                        Value::Char(c) => quote(&mut self.out, &[*c]),
                        Value::Vector(Column::Chars(b)) => quote(&mut self.out, b),
                        _ => quote(
                            &mut self.out,
                            value::atom_body_digits(&k, self.digits).as_bytes(),
                        ),
                    }
                    self.out.push(b':');
                    self.value(&d.values().item(i).ok_or_else(super::length)?, depth + 1)?;
                }
                self.out.push(b'}');
            }
            Value::Vector(Column::Chars(b)) => quote(&mut self.out, b),
            Value::Vector(_) | Value::List(_) => {
                self.out.push(b'[');
                for i in 0..x.count() {
                    if i > 0 {
                        self.out.push(b',');
                    }
                    self.value(&x.item(i).ok_or_else(type_err)?, depth + 1)?;
                }
                self.out.push(b']');
            }
            Value::Bool(v) => self.out.extend(if *v { &b"true"[..] } else { b"false" }),
            Value::Unit => self.out.extend(b"null"),
            Value::Short(_) | Value::Int(_) | Value::Long(_) if super::atom_is_null(x) => {
                self.out.extend(b"null")
            }
            Value::Short(n) => write!(&mut self.out, "{n}").expect("memory buffer"),
            Value::Int(n) => write!(&mut self.out, "{n}").expect("memory buffer"),
            Value::Long(n) => write!(&mut self.out, "{n}").expect("memory buffer"),
            Value::Float(f) => self.float(*f),
            Value::Real(f) => self.float(f64::from(*f)),
            Value::Char(c) => quote(&mut self.out, &[*c]),
            Value::Symbol(s) => quote(&mut self.out, s.as_bytes()),
            Value::Enum(d, i) => return self.value(&d.resolve_value(*i), depth),
            Value::Disk(_) => return Err(type_err()),
            x => {
                let mut s = value::atom_body_digits(x, self.digits);
                if (-19..=-12).contains(&x.type_code()) && super::atom_is_null(x) {
                    s.clear();
                } else if matches!(
                    x,
                    Value::Timestamp(_) | Value::Datetime(_) | Value::Month(_) | Value::Date(_)
                ) {
                    s = s.replacen('.', "-", 2).replace('D', "T");
                }
                quote(&mut self.out, s.as_bytes());
            }
        }
        Ok(())
    }
}

pub(crate) fn encode(v: &Value, digits: usize, null_inf: bool) -> Result<Value, QError> {
    let mut w = Writer {
        out: Vec::new(),
        digits,
        null_inf,
    };
    w.value(v, 0)?;
    Ok(Value::Vector(Column::Chars(w.out.into())))
}

pub(crate) fn with_options(v: &Value, digits: usize) -> Result<Value, QError> {
    let Value::List(items) = v else {
        return Err(type_err());
    };
    let [x, Value::Dict(options)] = &items[..] else {
        return Err(type_err());
    };
    let Value::Vector(Column::Symbols(keys)) = options.keys() else {
        return Err(type_err());
    };
    if keys.iter().any(|k| k.as_bytes() != b"null0w") {
        return Err(type_err());
    }
    let null_inf = match keys
        .iter()
        .position(|k| k.as_bytes() == b"null0w")
        .and_then(|i| options.values().item(i))
    {
        Some(Value::Bool(b)) => b,
        Some(Value::Vector(Column::Bools(b))) if !b.is_empty() => b[0],
        Some(Value::List(v)) if v.is_empty() => false,
        None => false,
        _ => return Err(type_err()),
    };
    encode(x, digits, null_inf)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn skip(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\t' | b'\r')) {
            self.pos += 1;
        }
    }
    fn illegal(&self) -> QError {
        QError::from_text(&format!(
            "illegal char {} at {}",
            char::from(self.peek().unwrap_or(b' ')),
            self.pos
        ))
    }
    fn partial(&self) -> QError {
        QError::from_text(&format!("partial token at {}", self.pos + 1))
    }
    fn take(&mut self, byte: u8) -> Result<(), QError> {
        if self.peek() != Some(byte) {
            return Err(self.illegal());
        }
        self.pos += 1;
        Ok(())
    }
    fn word(&mut self, word: &[u8], value: Value) -> Result<Value, QError> {
        for &b in word {
            self.take(b)?;
        }
        Ok(value)
    }
    fn digits(&mut self) -> Result<(), QError> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(self.illegal());
        }
        Ok(())
    }
    fn number(&mut self) -> Result<Value, QError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        if self.peek() == Some(b'I') {
            return self.word(b"Infinity", Value::Float(f64::NEG_INFINITY));
        }
        if self.peek() == Some(b'0') {
            self.pos += 1;
        } else {
            self.digits()?;
        }
        let mut decimal = false;
        if self.peek() == Some(b'.') {
            decimal = true;
            self.pos += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            decimal = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).expect("numeric token");
        let f = if decimal {
            s.parse::<f64>().map_err(|_| self.illegal())?
        } else {
            s.parse::<i64>().unwrap_or(if s.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            }) as f64
        };
        Ok(Value::Float(f))
    }
    fn hex(&mut self) -> Result<u16, QError> {
        let mut n = 0;
        for _ in 0..4 {
            n = n * 16
                + char::from(self.peek().ok_or_else(|| self.partial())?)
                    .to_digit(16)
                    .ok_or_else(|| self.illegal())? as u16;
            self.pos += 1;
        }
        Ok(n)
    }
    fn string(&mut self) -> Result<Vec<u8>, QError> {
        self.take(b'"')?;
        let mut s = Vec::new();
        loop {
            let b = self.peek().ok_or_else(|| self.partial())?;
            if b < 32 {
                return Err(self.illegal());
            }
            self.pos += 1;
            match b {
                b'"' => return Ok(s),
                b'\\' => {
                    let escape = self.peek().ok_or_else(|| self.partial())?;
                    if !b"\"\\/bfnrtu".contains(&escape) {
                        return Err(self.illegal());
                    }
                    self.pos += 1;
                    match escape {
                        b'u' => {
                            let high = self.hex()?;
                            let n = if (0xd800..=0xdbff).contains(&high) {
                                self.take(b'\\')?;
                                self.take(b'u')?;
                                let low = self.hex()?;
                                if !(0xdc00..=0xdfff).contains(&low) {
                                    return Err(self.illegal());
                                }
                                0x10000
                                    + ((u32::from(high) - 0xd800) << 10)
                                    + (u32::from(low) - 0xdc00)
                            } else {
                                u32::from(high)
                            };
                            let c = char::from_u32(n).ok_or_else(|| self.illegal())?;
                            s.extend(c.encode_utf8(&mut [0; 4]).as_bytes());
                        }
                        b'b' => s.push(8),
                        b'f' => s.push(12),
                        b'n' => s.push(10),
                        b'r' => s.push(13),
                        b't' => s.push(9),
                        b => s.push(b),
                    }
                }
                b => s.push(b),
            }
        }
    }
    fn container(&mut self, object: bool, depth: usize) -> Result<Value, QError> {
        self.pos += 1;
        let close = if object { b'}' } else { b']' };
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        self.skip();
        if self.peek() != Some(close) {
            loop {
                if object {
                    keys.push(Sym::from_bytes(&self.string()?));
                    self.skip();
                    self.take(b':')?;
                }
                vals.push(self.value(depth + 1)?);
                self.skip();
                match self.peek() {
                    Some(b) if b == close => break,
                    Some(b',') => {
                        self.pos += 1;
                        self.skip();
                    }
                    None => {
                        return Err(QError::from_text(&format!(
                            "unclosed {} at {}",
                            char::from(close),
                            self.pos + 1
                        )));
                    }
                    _ => return Err(self.illegal()),
                }
            }
        }
        self.take(close)?;
        if object {
            dict(symbols(keys), if depth == 0 { Value::from_items(vals) } else { Value::List(vals.into()) })
        } else {
            Ok(Value::from_items(vals))
        }
    }
    fn value(&mut self, depth: usize) -> Result<Value, QError> {
        depth_check(depth)?;
        self.skip();
        match self.peek() {
            Some(b'{') => self.container(true, depth),
            Some(b'[') => self.container(false, depth),
            Some(b'"') => Ok(Value::Vector(Column::Chars(self.string()?.into()))),
            Some(b't') => self.word(b"true", Value::Bool(true)),
            Some(b'f') => self.word(b"false", Value::Bool(false)),
            Some(b'n') => self.word(b"null", Value::Float(f64::NAN)),
            Some(b'N') => self.word(b"NaN", Value::Float(f64::NAN)),
            Some(b'I') => self.word(b"Infinity", Value::Float(f64::INFINITY)),
            Some(b'-' | b'0'..=b'9') => self.number(),
            None => Err(self.partial()),
            _ => Err(self.illegal()),
        }
    }
}

pub(crate) fn decode(v: &Value) -> Result<Value, QError> {
    let Value::Vector(Column::Chars(bytes) | Column::Bytes(bytes)) = v else {
        return Err(QError::from_text(&format!(
            "expected char or byte vector, but got type {}",
            v.type_code()
        )));
    };
    let mut p = Parser { bytes, pos: 0 };
    let result = p.value(0)?;
    p.skip();
    if p.pos != bytes.len() {
        return Err(p.illegal());
    }
    Ok(result)
}
