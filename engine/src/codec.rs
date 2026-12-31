//! The q binary value format, used by IPC message bodies, log records and
//! sequential object files. Encoding is little-endian; decoding accepts
//! either byte order.
use crate::{
    Column, Table, Value,
    items::{Attr, Items},
    parse::{self, Mode},
    sym::Sym,
    value::{Adverb, Builtin, Dict, Lambda, Projection},
};
use std::sync::Arc;

pub(crate) mod fixed;
pub use fixed::{column_from, vector_payload, vector_prefix};

/// The type byte of an error.
pub const ERROR: u8 = 0x80;
const MAX_DEPTH: usize = 256;

/// Bytes per item of a fixed-width vector type.
pub fn width(tag: u8) -> Option<usize> {
    match tag {
        1 | 4 | 10 => Some(1),
        2 => Some(16),
        5 => Some(2),
        6 | 8 | 13 | 14 | 17..=20 => Some(4),
        7 | 9 | 12 | 15 | 16 => Some(8),
        _ => None,
    }
}

/// The little-endian items of a fixed-width column; `None` for symbols.
/// Enumerations give their indices.
pub fn payload(column: &Column) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    append_payload(column, &mut bytes)?;
    Some(bytes)
}

pub(crate) fn append_payload(column: &Column, out: &mut Vec<u8>) -> Option<()> {
    append_payload_range(column, 0..column.len(), out)
}

pub(crate) fn append_payload_range(column: &Column, range: std::ops::Range<usize>, out: &mut Vec<u8>) -> Option<()> {
    if range.start > range.end || range.end > column.len() { return None; }
    fn le<T: Copy, const N: usize>(out: &mut Vec<u8>, values: &[T], bytes: impl Fn(T) -> [u8; N]) {
        out.extend(values.iter().copied().flat_map(bytes));
    }
    let size = width(column.type_code() as u8)?;
    out.try_reserve(range.len().checked_mul(size)?).ok()?;
    match column {
        Column::Bools(v) => out.extend(v[range].iter().copied().map(u8::from)),
        Column::Guids(v) => out.extend_from_slice(v[range].as_flattened()),
        Column::Bytes(v) | Column::Chars(v) => out.extend_from_slice(&v[range]),
        Column::Shorts(v) => le(out, &v[range], i16::to_le_bytes),
        Column::Ints(v) | Column::Months(v) | Column::Dates(v) | Column::Minutes(v) | Column::Seconds(v)
        | Column::Times(v) | Column::Enums(_, v) => le(out, &v[range], i32::to_le_bytes),
        Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => le(out, &v[range], i64::to_le_bytes),
        Column::Reals(v) => le(out, &v[range], f32::to_le_bytes),
        Column::Floats(v) | Column::Datetimes(v) => le(out, &v[range], f64::to_le_bytes),
        Column::Symbols(_) | Column::Mixed(_) | Column::NestedTable(_) => return None,
    }
    Some(())
}

/// Decode exactly one fixed-width payload, using the positive vector tag.
/// Keep GUID bytes in transmission order and all floating-point bit patterns.
pub fn atom_from(tag: u8, bytes: &[u8], little: bool) -> Option<Value> {
    fn number<const N: usize>(bytes: &[u8], little: bool) -> Option<[u8; N]> {
        let mut raw = <[u8; N]>::try_from(bytes).ok()?;
        if !little { raw.reverse(); }
        Some(raw)
    }
    Some(match tag {
        1 if matches!(bytes, [0] | [1]) => Value::Bool(bytes[0] != 0),
        2 => Value::Guid(bytes.try_into().ok()?),
        4 if bytes.len() == 1 => Value::Byte(bytes[0]),
        5 => Value::Short(i16::from_le_bytes(number(bytes, little)?)),
        6 => Value::Int(i32::from_le_bytes(number(bytes, little)?)),
        7 => Value::Long(i64::from_le_bytes(number(bytes, little)?)),
        8 => Value::Real(f32::from_le_bytes(number(bytes, little)?)),
        9 => Value::Float(f64::from_le_bytes(number(bytes, little)?)),
        10 if bytes.len() == 1 => Value::Char(bytes[0]),
        12 => Value::Timestamp(i64::from_le_bytes(number(bytes, little)?)),
        13 => Value::Month(i32::from_le_bytes(number(bytes, little)?)),
        14 => Value::Date(i32::from_le_bytes(number(bytes, little)?)),
        15 => Value::Datetime(f64::from_le_bytes(number(bytes, little)?)),
        16 => Value::Timespan(i64::from_le_bytes(number(bytes, little)?)),
        17 => Value::Minute(i32::from_le_bytes(number(bytes, little)?)),
        18 => Value::Second(i32::from_le_bytes(number(bytes, little)?)),
        19 => Value::Time(i32::from_le_bytes(number(bytes, little)?)),
        _ => return None,
    })
}

fn count(n: usize) -> Result<[u8; 4], &'static str> {
    u32::try_from(n).map(u32::to_le_bytes).map_err(|_| "limit")
}

const LARGE_LIMIT: u64 = 1 << 40;
const SMALL_LIMIT: u64 = 1 << 31;

pub(crate) fn list_header(tag: u8, attr: Attr, n: u64, capability: u8, out: &mut Vec<u8>) -> Result<(), &'static str> {
    if n >= if capability >= 6 { LARGE_LIMIT } else { SMALL_LIMIT } { return Err("limit"); }
    if let Ok(short) = u32::try_from(n) {
        out.extend([tag, attr.code()]);
        out.extend(short.to_le_bytes());
    } else {
        out.extend([tag, attr.code() | 0x80]);
        out.extend(n.to_le_bytes());
    }
    Ok(())
}

/*
 * A frame that has outgrown the negotiated or configured limit stops
 * collecting bytes. Keep validating the remaining fields to report the
 * same first serialization error as the unbounded encoder.
 */
struct Output<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Output<'_> {
    fn fits(&mut self, n: usize) -> bool {
        self.exceeded |= n > self.limit.saturating_sub(self.bytes.len());
        !self.exceeded
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.fits(bytes.len()) { self.bytes.extend_from_slice(bytes); }
    }

    fn extend<const N: usize>(&mut self, bytes: [u8; N]) {
        self.extend_from_slice(&bytes);
    }

    fn push(&mut self, byte: u8) {
        if self.fits(1) { self.bytes.push(byte); }
    }

    fn list_header(&mut self, tag: u8, attr: Attr, n: u64, capability: u8) -> Result<(), &'static str> {
        if self.fits(if n > u32::MAX as u64 { 10 } else { 6 }) {
            list_header(tag, attr, n, capability, self.bytes)?;
        } else if n >= if capability >= 6 { LARGE_LIMIT } else { SMALL_LIMIT } {
            return Err("limit");
        }
        Ok(())
    }
}

/// q symbols and lambda namespaces have no length prefix on the wire.
fn encode_name(bytes: &[u8], out: &mut Output<'_>) -> Result<(), &'static str> {
    if bytes.contains(&0) { return Err("type"); }
    out.extend_from_slice(bytes);
    out.push(0);
    Ok(())
}

/// Enumerations travel as the symbols they stand for.
fn encode_column(column: &Column, out: &mut Output<'_>, depth: usize, capability: u8) -> Result<(), &'static str> {
    if let Column::NestedTable(t) = column { return write_value(&Value::Table(t.clone()), out, depth, capability); }
    if let Column::Mixed(items) = column {
        return write_value(&Value::List(items.clone()), out, depth, capability);
    }
    if matches!(column, Column::Enums(domain, _) if domain.uses_ordinals()) {
        return encode_column(&column.resolved(), out, depth, capability);
    }
    check_type(column.type_code(), capability)?;
    let tag = if matches!(column, Column::Enums(..)) { 11 } else { column.type_code() as u8 };
    out.list_header(tag, column.attr(), column.len() as u64, capability)?;
    match column {
        Column::Enums(domain, indices) => {
            for &i in indices { encode_name(domain.resolve(i).as_bytes(), out)?; }
        }
        Column::Symbols(values) => {
            for s in values {
                encode_name(s.as_bytes(), out)?;
            }
        }
        column => {
            let n = column.len().checked_mul(width(tag).ok_or("limit")?).ok_or("limit")?;
            if out.fits(n) { append_payload(column, out.bytes).ok_or("limit")?; }
        }
    }
    Ok(())
}

/// Size the last run of fixed-width columns from the schema alone.
/// A symbol column or enum before it still goes through normal encoding.
fn fixed_table_tail(table: &Table, capability: u8) -> Option<(usize, usize)> {
    let rows = table.row_count();
    if rows as u64 >= SMALL_LIMIT {
        return None;
    }
    let mut start = table.columns().len();
    let mut bytes = 0usize;
    for (_, column) in table.columns().iter().rev() {
        let tag = column.type_code();
        if tag == 20 || check_type(tag, capability).is_err() {
            break;
        }
        let Some(width) = width(tag as u8) else { break };
        // All these columns have the ordinary six-byte list header.
        bytes = bytes
            .checked_add(6)?
            .checked_add(rows.checked_mul(width)?)?;
        start -= 1;
    }
    (start < table.columns().len()).then_some((start, bytes))
}

/// The namespace as stored with a lambda: empty for the root, else without
/// its leading dot.
fn namespace_tag(namespace: &str) -> &str {
    if namespace == "." { "" } else { namespace.trim_start_matches('.') }
}

pub(crate) fn lambda_parts(lambda: &Lambda) -> (&str, Value) {
    let prefix = if lambda.syntax.mode == Mode::K { "k)" } else { "" };
    let source = format!("{prefix}{}", lambda.source());
    (namespace_tag(&lambda.namespace), Value::Vector(Column::Chars(source.into_bytes().into())))
}

pub(crate) fn from_lambda_parts(tag: &str, chars: &[u8]) -> Result<Value, DecodeError> {
    let text = std::str::from_utf8(chars).map_err(|_| DecodeError::Invalid("parse"))?;
    let (mode, source) = match text.strip_prefix("k)") {
        Some(rest) => (Mode::K, rest),
        None => (Mode::Q, text.strip_prefix("q)").unwrap_or(text)),
    };
    let syntax = parse::parse_lambda(source, mode).map_err(|_| DecodeError::Invalid("parse"))?;
    let namespace = if tag.is_empty() { ".".to_owned() } else { format!(".{tag}") };
    Ok(Value::Lambda(Arc::new(Lambda { syntax, namespace })))
}

/// Append the encoding of `value`. Fails with q's error text: `type` for a
/// value that has no wire form here, `limit` for one that is too large.
pub fn encode(value: &Value, out: &mut Vec<u8>) -> Result<(), &'static str> {
    encode_for(value, out, 3)
}

/// Append a value using the peer's negotiated q IPC type set. An error
/// leaves the caller's existing bytes intact.
pub fn encode_for(value: &Value, out: &mut Vec<u8>, capability: u8) -> Result<(), &'static str> {
    let start = out.len();
    let result = encode_at(value, out, 0, capability);
    if result.is_err() { out.truncate(start); }
    result
}

fn check_type(tag: i16, capability: u8) -> Result<(), &'static str> {
    match (tag.unsigned_abs(), capability) {
        (2, 0..=2) | (12 | 16, 0) => Err("type"),
        _ => Ok(()),
    }
}

pub(crate) fn encode_at(value: &Value, out: &mut Vec<u8>, depth: usize, capability: u8) -> Result<(), &'static str> {
    write_value(value, &mut Output { bytes: out, limit: usize::MAX, exceeded: false }, depth, capability)
}

fn write_value(value: &Value, out: &mut Output<'_>, depth: usize, capability: u8) -> Result<(), &'static str> {
    if depth > MAX_DEPTH {
        return Err("limit");
    }
    check_type(value.type_code(), capability)?;
    match value {
        Value::Unit => out.extend([101, 0]),
        Value::Vector(column) => encode_column(column, out, depth, capability)?,
        Value::List(items) => {
            out.list_header(0, items.attr(), items.len() as u64, capability)?;
            for item in items { write_value(item, out, depth + 1, capability)?; }
        }
        Value::Dict(dict) => {
            // A sorted dictionary has its own type.
            out.push(if dict.attr() == crate::items::Attr::Sorted { 127 } else { 99 });
            write_value(dict.keys(), out, depth + 1, capability)?;
            write_value(dict.values(), out, depth + 1, capability)?;
        }
        // A table is a flipped dictionary of column names to column vectors.
        Value::Table(table) => {
            /*
             * Avoid repeated exact growth for nested tables and appended
             * values. A standalone encoding starts empty or with a frame header.
             */
            let standalone = depth == 0 && out.bytes.len() <= 8;
            out.extend([98, table.attr().code(), 99]);
            let names = Column::Symbols(table.columns().iter().map(|(n, _)| Sym::from_name_key(n)).collect());
            encode_column(&names, out, depth + 1, capability)?;
            out.list_header(0, Attr::None, table.columns().len() as u64, capability)?;
            let mut columns = table.columns();
            if standalone && let Some((start, bytes)) = fixed_table_tail(table, capability) {
                for (_, column) in &columns[..start] {
                    encode_column(column, out, depth + 1, capability)?;
                }
                if out.fits(bytes) {
                    out.bytes.try_reserve_exact(bytes).map_err(|_| "limit")?;
                }
                columns = &columns[start..];
            }
            for (_, column) in columns {
                encode_column(column, out, depth + 1, capability)?;
            }
        }
        Value::Lambda(lambda) => {
            out.push(100);
            let (tag, source) = lambda_parts(lambda);
            encode_name(tag.as_bytes(), out)?;
            write_value(&source, out, depth + 1, capability)?;
        }
        /*
         * Standard-library helpers have names on both peers but no primitive opcode.
         * Send a q lambda that resolves the implementation in the receiving process.
         */
        Value::Function(function @ (Builtin::QAjf0 | Builtin::Ww)) => {
            out.extend([100, 0]);
            let call: &[u8] = if *function == Builtin::Ww {
                b"{[o;w;c;l;r].q.ww[o;w;c;l;r]}"
            } else {
                b"{[f;g;c;l;r].Q.ajf0[f;g;c;l;r]}"
            };
            let source = Value::Vector(Column::Chars(call.to_vec().into()));
            write_value(&source, out, depth + 1, capability)?;
        }
        Value::Function(builtin) => {
            let (tag, opcode) = builtin.opcode().ok_or("type")?;
            out.extend([tag, opcode]);
        }
        Value::Hole => out.extend([101, 0xff]),
        Value::Iterator(adverb) => out.extend([103, adverb.code()]),
        Value::Projection(projection) => {
            out.push(104);
            out.extend(count(projection.args.len() + 1)?);
            write_value(&projection.function, out, depth + 1, capability)?;
            for arg in &projection.args {
                write_value(arg.as_ref().unwrap_or(&Value::Hole), out, depth + 1, capability)?;
            }
        }
        Value::Composition(functions) => {
            out.push(105);
            out.extend(count(functions.len())?);
            for function in functions.iter() { write_value(function, out, depth + 1, capability)?; }
        }
        Value::Derived(adverb, function) => {
            out.push(106 + adverb.code());
            write_value(function, out, depth + 1, capability)?;
        }
        Value::Symbol(s) => {
            out.push(0xf5);
            encode_name(s.as_bytes(), out)?;
        }
        Value::Enum(domain, index) => write_value(&domain.resolve_value(*index), out, depth, capability)?,
        /*
         * Callers load on-disk tables before encoding them.
         * A splayed table travels as its column names over its directory.
         */
        Value::Disk(table) => {
            let crate::disk::Layout::Splayed { source, .. } = &table.layout else { return Err("par") };
            out.extend([98, 0, 99]);
            encode_column(&Column::Symbols(table.columns.iter().map(|n| Sym::from_name_key(n)).collect()), out, depth + 1, capability)?;
            out.push(245);
            encode_name(source.as_bytes(), out)?;
        }
        atom => {
            out.push(atom.type_code() as u8);
            match atom {
                Value::Bool(v) => out.push(u8::from(*v)),
                Value::Guid(v) => out.extend_from_slice(v),
                Value::Byte(v) | Value::Char(v) => out.push(*v),
                Value::Short(v) => out.extend(v.to_le_bytes()),
                Value::Int(v) | Value::Month(v) | Value::Date(v) | Value::Minute(v)
                | Value::Second(v) | Value::Time(v) => out.extend(v.to_le_bytes()),
                Value::Long(v) | Value::Timestamp(v) | Value::Timespan(v) => out.extend(v.to_le_bytes()),
                Value::Real(v) => out.extend(v.to_le_bytes()),
                Value::Float(v) | Value::Datetime(v) => out.extend(v.to_le_bytes()),
                _ => return Err("type"),
            }
        }
    }
    Ok(())
}

/// Why bytes could not be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes end inside a value.
    Truncated,
    /// The bytes do not form a supported value. The text is a q error.
    Invalid(&'static str),
}

struct Cursor<'a> {
    charge: Option<&'a mut dyn FnMut(usize) -> bool>,
    normalize_atoms: bool,
    bytes: &'a [u8],
    pos: usize,
    little: bool,
}

impl<'a> Cursor<'a> {
    /*
     * IPC credits cover collection storage before allocation. Include
     * owned-buffer and index cells, plus growth slack for fallible collect.
     */
    fn collection<T>(&mut self, n: usize) -> Result<(), DecodeError> {
        if let Some(charge) = self.charge.as_mut() {
            let bytes = n.saturating_mul(size_of::<T>()).saturating_add(128);
            if !charge(bytes) { return Err(DecodeError::Invalid("wsfull")); }
        }
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).filter(|&end| end <= self.bytes.len()).ok_or(DecodeError::Truncated)?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn cstring_bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let rest = &self.bytes[self.pos..];
        /*
         * Most names fit in a short prefix. Scan longer spellings and
         * unterminated fields in bulk after checking those first bytes.
         */
        let end = match rest.split_at_checked(16) {
            Some((head, tail)) => head
                .iter()
                .position(|&b| b == 0)
                .or_else(|| memchr::memchr(0, tail).map(|p| head.len() + p)),
            None => rest.iter().position(|&b| b == 0),
        }
        .ok_or(DecodeError::Truncated)?;
        let slice = &rest[..end];
        self.pos += end + 1;
        Ok(slice)
    }

    fn cstring(&mut self) -> Result<String, DecodeError> {
        Ok(String::from_utf8_lossy(self.cstring_bytes()?).into_owned())
    }

    // Keep this scratch array off the recursive value decoder's stack.
    #[inline(never)]
    fn append_names<const N: usize>(&mut self, out: &mut Vec<Sym>, mut remaining: usize) {
        let mut words = [&[][..]; N];
        while remaining != 0 && self.pos < self.bytes.len() {
            let start = self.pos;
            let mut used = 0;
            while used < words.len().min(remaining) {
                let Ok(word) = self.cstring_bytes() else {
                    // Complete spellings before a truncated name still enter the table.
                    Sym::append_interned(&words[..used], out);
                    return;
                };
                words[used] = word;
                used += 1;
                if self.pos - start >= 4096 {
                    break;
                }
            }
            Sym::append_interned(&words[..used], out);
            remaining -= used;
        }
    }

    fn symbols(&mut self, out: &mut Vec<Sym>, limit: usize) {
        /*
         * A file can contain appended names and a frame can end mid-name.
         * Reserve only for complete spellings. Stop counting in the block
         * containing the last name to avoid scanning later fields repeatedly.
         */
        if limit >= 4096 {
            let mut complete = 0;
            for block in self.bytes[self.pos..].chunks(4096) {
                complete += memchr::memchr_iter(0, block).count();
                if complete >= limit {
                    break;
                }
            }
            out.reserve_exact(complete.min(limit));
        }
        /*
         * Small vectors avoid initializing a large array of slice
         * descriptors. Longer vectors share a lock across more names.
         */
        if limit <= 32 {
            self.append_names::<32>(out, limit);
        } else {
            self.append_names::<256>(out, limit);
        }
    }

    fn length_word(&mut self, wide: bool, width: usize) -> Result<usize, DecodeError> {
        let little = self.little;
        let n = if wide {
            let raw = self.take(8)?.try_into().expect("eight bytes");
            if little { u64::from_le_bytes(raw) } else { u64::from_be_bytes(raw) }
        } else {
            let raw = self.take(4)?.try_into().expect("four bytes");
            u64::from(if little { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) })
        };
        if n >= LARGE_LIMIT { return Err(DecodeError::Invalid("limit")); }
        let n = usize::try_from(n).map_err(|_| DecodeError::Truncated)?;
        if n > (self.bytes.len() - self.pos) / width { return Err(DecodeError::Truncated); }
        Ok(n)
    }

    fn list_header(&mut self, width: usize) -> Result<(u8, usize), DecodeError> {
        let attr = self.byte()?;
        Ok((attr & 0x7f, self.length_word(attr & 0x80 != 0, width)?))
    }

    fn fixed_bytes(&mut self, tag: u8) -> Result<(Attr, &'a [u8]), DecodeError> {
        let size = fixed::vector_width(tag).ok_or(DecodeError::Invalid("type"))?;
        let (attr, n) = self.list_header(size)?;
        let attr = Attr::from_code(attr).ok_or(DecodeError::Invalid("type"))?;
        self.collection::<u8>(n * size)?;
        Ok((attr, self.take(n * size)?))
    }

    fn value(&mut self, depth: usize) -> Result<Value, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::Invalid("limit"));
        }
        let tag = self.byte()?;
        Ok(match tag {
            0xf5 => Value::Symbol(Sym::from_bytes(self.cstring_bytes()?)),
            // Atoms: the negated type, then one item.
            0xed..=0xff => {
                let ty = (256 - u16::from(tag)) as u8;
                let size = width(ty).filter(|_| ty != 20).ok_or(DecodeError::Invalid("type"))?;
                let little = self.little;
                atom_from(ty, self.take(size)?, little).ok_or(DecodeError::Invalid("type"))?
            }
            11 => {
                let (attr, n) = self.list_header(1)?;
                let attr = Attr::from_code(attr).ok_or(DecodeError::Invalid("type"))?;
                self.collection::<Sym>(n.saturating_mul(2))?;
                let mut symbols = Vec::new();
                self.symbols(&mut symbols, n);
                if symbols.len() != n {
                    return Err(DecodeError::Truncated);
                }
                let symbols = Items::from(symbols);
                Value::Vector(Column::Symbols(symbols.with_attr(attr)))
            }
            1..=19 => {
                let (attr, bytes) = self.fixed_bytes(tag)?;
                let column =
                    column_from(tag, bytes, self.little).ok_or(DecodeError::Invalid("type"))?;
                Value::Vector(column.with_attr(attr))
            }
            0 => {
                let (attr, n) = self.list_header(1)?;
                let attr = Attr::from_code(attr).unwrap_or_default();
                self.collection::<Value>(n.saturating_mul(2))?;
                let items: Items<Value> = (0..n).map(|_| self.value(depth + 1)).collect::<Result<_, _>>()?;
                let attr = if crate::table::list_has(&items, attr) { attr } else { Attr::None };
                if self.normalize_atoms && let Some(column) = Column::from_atoms(&items) {
                    Value::Vector(column.with_attr(attr))
                } else {
                    Value::List(items.with_attr(attr))
                }
            }
            99 | 127 => {
                self.collection::<Dict>(1)?;
                let keys = self.value(depth + 1)?;
                let values = self.value(depth + 1)?;
                let dict = Dict::new(keys, values).map_err(DecodeError::Invalid)?;
                Value::Dict(Arc::new(if tag == 127 { dict.with_attr(crate::items::Attr::Sorted) } else { dict }))
            }
            98 => {
                let attr = crate::items::Attr::from_code(self.byte()?).unwrap_or_default();
                if self.byte()? != 99 { return Err(DecodeError::Invalid("type")); }
                let Value::Vector(Column::Symbols(names)) = self.value(depth + 1)? else {
                    return Err(DecodeError::Invalid("type"));
                };
                let columns = match self.value(depth + 1)? {
                    Value::List(items) => items,
                    Value::Vector(column) if names.len() == 1 => vec![Value::Vector(column)].into(),
                    _ => return Err(DecodeError::Invalid("type")),
                };
                if columns.len() != names.len() { return Err(DecodeError::Invalid("length")); }
                self.collection::<(String, Column)>(names.len().saturating_mul(2))?;
                let columns = names.into_iter().zip(columns).map(|(name, column)| match column {
                    Value::Vector(column) => Ok((name.name_key().into_owned(), column)),
                    Value::List(items) => Ok((name.name_key().into_owned(), Column::Mixed(items))),
                    Value::Table(t) => Ok((name.name_key().into_owned(), Column::NestedTable(t))),
                    _ => Err(DecodeError::Invalid("type")),
                }).collect::<Result<Vec<_>, _>>()?;
                Value::Table(Arc::new(Table::new(columns).map_err(|_| DecodeError::Invalid("length"))?.with_attr(attr)))
            }
            100 => {
                let tag = self.cstring()?;
                let Value::Vector(Column::Chars(text)) = self.value(depth + 1)? else {
                    return Err(DecodeError::Invalid("type"));
                };
                from_lambda_parts(&tag, &text)?
            }
            103 => Value::Iterator(Adverb::from_code(self.byte()?).ok_or(DecodeError::Invalid("type"))?),
            104 | 105 => {
                let n = self.length_word(false, 1)?;
                self.collection::<Value>(n.saturating_mul(2))?;
                let items = (0..n).map(|_| self.value(depth + 1)).collect::<Result<Vec<_>, _>>()?;
                if tag == 105 {
                    Value::Composition(Arc::new(items))
                } else {
                    let mut items = items.into_iter();
                    let function = items.next().ok_or(DecodeError::Invalid("length"))?;
                    let args = items.map(|item| (!matches!(item, Value::Hole)).then_some(item)).collect();
                    Value::Projection(Arc::new(Projection { function, args }))
                }
            }
            106..=111 => {
                self.collection::<Value>(1)?;
                Value::Derived(Adverb::from_code(tag - 106).expect("in range"), Arc::new(self.value(depth + 1)?))
            }
            101 | 102 => match (tag, self.byte()?) {
                (101, 0) => Value::Unit,
                (101, 0xff) => Value::Hole,
                (tag, opcode) => Value::Function(Builtin::from_opcode(tag, opcode).ok_or(DecodeError::Invalid("type"))?),
            },
            _ => return Err(DecodeError::Invalid("type")),
        })
    }
}

/// Append complete zero-terminated names and return the number of bytes
/// consumed. A domain writer can repair a torn tail while a reader rejects it.
pub(crate) fn append_symbols(bytes: &[u8], out: &mut Vec<Sym>) -> usize {
    let mut cursor = Cursor {
        charge: None,
        bytes,
        pos: 0,
        little: true,
        normalize_atoms: false,
    };
    cursor.symbols(out, bytes.len());
    cursor.pos
}

/// Decode one value at the start of `bytes`, returning it and the number of
/// bytes it occupied.
pub fn decode(bytes: &[u8], little: bool) -> Result<(Value, usize), DecodeError> {
    decode_at(bytes, little, 0)
}

pub(crate) fn decode_at(bytes: &[u8], little: bool, depth: usize) -> Result<(Value, usize), DecodeError> {
    let mut cursor = Cursor { charge: None, bytes, pos: 0, little, normalize_atoms: false };
    let value = cursor.value(depth)?;
    Ok((value, cursor.pos))
}

/// The frame size uses a high byte followed by a byte-order-dependent low word.
pub fn frame_length(header: &[u8]) -> Result<usize, &'static str> {
    let h = header.get(..8).ok_or("length")?;
    if h[0] > 1 || h[1] > 2 || h[2] > 2 { return Err("type"); }
    let raw = h[4..8].try_into().expect("four bytes");
    let low = if h[0] == 1 { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) };
    usize::try_from((u64::from(h[3]) << 32) | u64::from(low)).map_err(|_| "limit")
}

pub(crate) fn write_length(header: &mut [u8], length: u64) -> Result<(), &'static str> {
    if length >= LARGE_LIMIT { return Err("limit"); }
    header[3] = (length >> 32) as u8;
    let low = length as u32;
    let bytes = if header[0] == 1 { low.to_le_bytes() } else { low.to_be_bytes() };
    header[4..8].copy_from_slice(&bytes);
    Ok(())
}

/// Serialize directly into a complete little-endian message.
pub fn encode_frame(value: &Value, kind: u8, capability: u8) -> Result<Vec<u8>, &'static str> {
    encode_limited(value, kind, capability, usize::MAX)?.ok_or("limit")
}

pub(crate) fn frame_limit(limit: usize, capability: u8) -> usize {
    if capability < 5 {
        limit.min(1 << 31)
    } else {
        limit
    }
}

/// None indicates a valid encoding too large for this connection. The
/// caller distinguishes framing errors from q serialization diagnostics.
pub(crate) fn encode_limited(value: &Value, kind: u8, capability: u8, limit: usize) -> Result<Option<Vec<u8>>, &'static str> {
    let mut bytes = vec![1, kind, 0, 0, 0, 0, 0, 0];
    let limit = frame_limit(limit, capability);
    let mut out = Output { bytes: &mut bytes, limit, exceeded: false };
    write_value(value, &mut out, 0, capability)?;
    if out.exceeded { return Ok(None); }
    let len = bytes.len() as u64;
    write_length(&mut bytes, len)?;
    Ok(Some(bytes))
}

/// Check the header and exact byte length of a complete IPC frame.
pub fn frame_flags(bytes: &[u8]) -> Result<(bool, bool), &'static str> {
    if frame_length(bytes)? != bytes.len() { return Err("length"); }
    Ok((bytes[0] == 1, bytes[2] != 0))
}

/// Uncompressed size and first token position for either compression format.
pub fn expanded_length(message: &[u8]) -> Option<(usize, usize)> {
    let little = *message.first()? == 1;
    let (length, start) = match message.get(2)? {
        1 => {
            let raw = message.get(8..12)?.try_into().ok()?;
            (u64::from(if little { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) }), 12)
        }
        2 => {
            let raw = message.get(8..16)?.try_into().ok()?;
            (if little { u64::from_le_bytes(raw) } else { u64::from_be_bytes(raw) }, 16)
        }
        _ => return None,
    };
    if !(8..LARGE_LIMIT).contains(&length) { return None; }
    Some((usize::try_from(length).ok()?, start))
}

/// Decode a complete message body: a value, or the text of a q error.
pub fn decode_message(bytes: &[u8], little: bool) -> Result<Result<Value, String>, DecodeError> {
    decode_charged(bytes, little, None)
}

pub(crate) fn decode_charged<'a>(
    bytes: &'a [u8], little: bool, charge: Option<&'a mut dyn FnMut(usize) -> bool>,
) -> Result<Result<Value, String>, DecodeError> {
    /*
     * q IPC normalizes a general list of like atoms on receipt. Durable
     * object decoding preserves the encoded type so namespace replay is exact.
     */
    let mut cursor = Cursor { charge, bytes, pos: 0, little, normalize_atoms: true };
    if bytes.first() == Some(&ERROR) {
        cursor.pos = 1;
        let error = cursor.cstring()?;
        if cursor.pos != bytes.len() { return Err(DecodeError::Invalid("length")); }
        return Ok(Err(error));
    }
    let value = cursor.value(0)?;
    if cursor.pos != bytes.len() {
        return Err(DecodeError::Invalid("length"));
    }
    Ok(Ok(value))
}

/// Decode the values that follow one another to the end of `bytes`, as in
/// a log. Returns the values and the offset after the last complete one.
pub fn decode_all(bytes: &[u8], little: bool) -> (Vec<Value>, usize, Option<DecodeError>) {
    let mut values = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        match decode(&bytes[pos..], little) {
            Ok((value, used)) => {
                values.push(value);
                pos += used;
            }
            Err(error) => return (values, pos, Some(error)),
        }
    }
    (values, pos, None)
}

/// The body of an error response.
pub fn encode_error(text: &str) -> Vec<u8> {
    let mut out = vec![ERROR];
    out.extend(text.bytes().take_while(|&b| b != 0));
    out.push(0);
    out
}

/// Compress a serialized message (its 8-byte header first) with q's IPC
/// scheme, as `-18!` and compressed IPC do: literal bytes and two-byte back
/// references (a hash of the next two bytes and a run length) under flag
/// bytes, after a header whose third byte is 1 and which holds the original
/// length at bytes 8..12. `None` when the result would not be under half
/// the input, in which case q sends the message as it is.
pub fn compress(message: &[u8]) -> Option<Vec<u8>> {
    let total = message.len();
    if frame_flags(message).ok()?.1 || total < 32 { return None; }
    let little = message[0] == 1;
    let half = total / 2;
    let mut output = Vec::new();
    output.try_reserve_exact(half).ok()?;
    output.resize(half, 0);
    output[..4].copy_from_slice(&message[..4]);
    let mut written = if let Ok(n) = u32::try_from(total) {
        output[2] = 1;
        output[8..12].copy_from_slice(&if little { n.to_le_bytes() } else { n.to_be_bytes() });
        12
    } else {
        output[2] = 2;
        let n = total as u64;
        output[8..16].copy_from_slice(&if little { n.to_le_bytes() } else { n.to_be_bytes() });
        16
    };
    let limit = half.checked_sub(written + 5)?;
    let mut flags_at = written;
    let mut flags = 0u8;
    if total >= 9 {
        let mut table = [0usize; 256];
        let (mut bit, mut hash, mut previous_hash, mut pending) = (0u8, 0usize, 0usize, 0usize);
        let mut source = 8usize;
        while source < total {
            if bit == 0 {
                if written > limit {
                    return None;
                }
                output[flags_at] = flags;
                flags_at = written;
                written += 1;
                bit = 1;
                flags = 0;
            }
            let mut position = 0usize;
            let literal = source + 3 > total || {
                hash = usize::from(message[source] ^ message[source + 1]);
                position = table[hash];
                position == 0 || message[position] != message[source]
            };
            if pending != 0 {
                table[previous_hash] = pending;
                pending = 0;
            }
            if literal {
                previous_hash = hash;
                pending = source;
                output[written] = message[source];
                written += 1;
                source += 1;
            } else {
                table[hash] = source;
                flags |= bit;
                position += 2;
                source += 2;
                let start = source;
                let end = (source + 255).min(total);
                if source < total && message[position] == message[source] {
                    source += 1;
                    while source < end {
                        position += 1;
                        if message[position] != message[source] {
                            break;
                        }
                        source += 1;
                    }
                }
                output[written] = hash as u8;
                output[written + 1] = (source - start) as u8;
                written += 2;
            }
            bit = bit.wrapping_mul(2);
        }
    }
    output[flags_at] = flags;
    output.truncate(written);
    write_length(&mut output, written as u64).ok()?;
    Some(output)
}

/// Expand a message compressed by [`compress`] (or by q) into the plain
/// message, its header's compression byte cleared. `None` when it is
/// truncated or inconsistent.
pub fn decompress(message: &[u8]) -> Option<Vec<u8>> {
    if !frame_flags(message).ok()?.1 { return None; }
    let (length, start) = expanded_length(message)?;
    // A reference uses two input bytes and emits at most 257 output bytes.
    if length as u64 > 8 + (message.len() - start) as u64 * 129 { return None; }
    let mut output = Vec::new();
    output.try_reserve_exact(length).ok()?;
    output.resize(length, 0);
    let mut table = [0usize; 256];
    let (mut read, mut target, mut hashed) = (start, 8usize, 8usize);
    let (mut bit, mut flags) = (0u8, 0u8);
    while target < length {
        if bit == 0 {
            flags = *message.get(read)?;
            read += 1;
            bit = 1;
        }
        let reference = flags & bit != 0;
        let mut run = 0usize;
        let after = if reference {
            let origin = table[usize::from(*message.get(read)?)];
            run = usize::from(*message.get(read + 1)?);
            if origin == 0 || target + run + 2 > length {
                return None;
            }
            read += 2;
            for offset in 0..run + 2 {
                output[target + offset] = output[origin + offset];
            }
            target + 2
        } else {
            output[target] = *message.get(read)?;
            read += 1;
            target + 1
        };
        while hashed + 1 < after {
            table[usize::from(output[hashed] ^ output[hashed + 1])] = hashed;
            hashed += 1;
        }
        target = after;
        if reference {
            target += run;
            hashed = target;
        }
        bit = bit.wrapping_mul(2);
    }
    output[..4].copy_from_slice(&message[..4]);
    output[2] = 0;
    write_length(&mut output, length as u64).ok()?;
    Some(output)
}

#[cfg(test)]
mod tests {
    #[test]
    fn fixed_atoms_match_columns_in_both_byte_orders_and_reject_bad_lengths() {
        for tag in 1u8..=19 {
            let Some(size) = width(tag) else { continue; };
            for little in [true, false] {
                for fill in [0, 1, 0x80, 0xff] {
                    let bytes = (0..size).map(|i| fill ^ i as u8).collect::<Vec<_>>();
                    let want = column_from(tag, &bytes, little).map(|c| c.item(0));
                    match (atom_from(tag, &bytes, little), want) {
                        (Some(a), Some(b)) => assert!(a.identical(&b)),
                        (None, None) => assert_eq!(tag, 1),
                        _ => panic!("atom mismatch for tag {tag}"),
                    }
                    assert!(atom_from(tag, &bytes[1..], little).is_none());
                    let mut truncated = vec![tag.wrapping_neg()];
                    truncated.extend_from_slice(&bytes[1..]);
                    assert_eq!(decode(&truncated, little), Err(DecodeError::Truncated));
                }
            }
        }
        assert_eq!(atom_from(1, &[2], true), None);
        assert_eq!(atom_from(9, &u64::MAX.to_le_bytes(), true).unwrap().type_code(), -9);
    }

    use super::*;
    use crate::parse::{Expr, parse};

    #[test]
    fn symbol_vectors_keep_byte_spellings_attributes_and_partial_admission() {
        let word = b"codec-prefix-\xff-many";
        assert!(Sym::try_intern(word, 0, 0).is_none());
        let mut bytes = vec![11, 0];
        bytes.extend(259u32.to_le_bytes());
        bytes.extend([0; 257]);
        bytes.extend_from_slice(word);
        bytes.extend_from_slice(b"\0unterminated");
        let mut credit = 0;
        let rejected = decode_charged(
            &bytes,
            true,
            Some(&mut |n| {
                credit += n;
                false
            }),
        );
        assert_eq!(credit, 2 * 259 * size_of::<Sym>() + 128);
        assert_eq!(rejected, Err(DecodeError::Invalid("wsfull")));
        assert!(Sym::try_intern(word, 0, 0).is_none());

        assert_eq!(decode_message(&bytes, true), Err(DecodeError::Truncated));
        let prefix = Sym::try_intern(word, 0, 0).unwrap();
        assert_eq!(prefix.as_bytes(), word);

        for n in [0u32, 1, 7, 31, 32, 33, 255, 256, 257, 4097] {
            let mut input = vec![11, 0];
            input.extend(n.to_be_bytes());
            for i in 0..n {
                if i == 31 {
                    input.extend([b'Z'; 5000]);
                } else if i % 2 == 0 {
                    input.extend(word);
                }
                input.push(0);
            }
            let answer = decode_message(&input, false).unwrap().unwrap();
            input[2..6].copy_from_slice(&n.to_le_bytes());
            let mut out = Vec::new();
            encode(&answer, &mut out).unwrap();
            assert!(out == input, "{n} names");
        }
        let sorted = b"\x0b\x01\x03\0\0\0\0a\0\xff\0";
        let result = decode_message(sorted, true).unwrap().unwrap();
        let Value::Vector(Column::Symbols(items)) = result else {
            panic!()
        };
        assert_eq!(items.attr(), Attr::Sorted);
    }

    #[test]
    fn cstrings_stop_at_the_first_terminator_without_consuming_a_torn_field() {
        for offset in 0..32 {
            for n in (0..35).chain([63, 128, 4095, 4096, 4097, 65535]) {
                let mut bytes = vec![0; offset];
                bytes.resize(offset + n, 0xff);
                bytes.extend_from_slice(b"\0\0next\0unfinished");
                let mut cursor = Cursor {
                    bytes: &bytes,
                    pos: offset,
                    little: false,
                    normalize_atoms: false,
                    charge: None,
                };
                assert_eq!(cursor.cstring_bytes().unwrap(), &bytes[offset..offset + n]);
                assert_eq!(cursor.cstring_bytes().unwrap(), b"");
                assert_eq!(cursor.cstring_bytes().unwrap(), b"next");
                let start = cursor.pos;
                assert_eq!(cursor.cstring_bytes(), Err(DecodeError::Truncated));
                assert_eq!(cursor.pos, start);
                cursor.bytes = &bytes[..offset + n];
                cursor.pos = offset;
                assert_eq!(cursor.cstring_bytes(), Err(DecodeError::Truncated));
                assert_eq!(cursor.pos, offset);
            }
        }
    }

    #[test]
    fn counted_symbol_capacity_stops_at_the_vector_or_last_complete_name() {
        let word = [0xff; 79];
        let mut bytes = vec![1; 7];
        let n = 4097;
        for _ in 0..n {
            bytes.extend(word);
            bytes.push(0);
        }
        let end = bytes.len();
        bytes.extend([0; 4096]);
        let read = |bytes: &[u8], limit| {
            let mut cursor = Cursor {
                bytes,
                pos: 7,
                little: true,
                normalize_atoms: false,
                charge: None,
            };
            let mut names = Vec::new();
            cursor.symbols(&mut names, limit);
            assert!(names.iter().all(|s| s.as_bytes() == word));
            (cursor.pos, names.len(), names.capacity())
        };
        assert_eq!(read(&bytes, n), (end, n, n));
        assert_eq!(read(&bytes[..end - 1], n), (end - 80, n - 1, n - 1));
        assert_eq!(read(&[1; 65536], 65529), (7, 0, 0));
    }

    #[test]
    fn table_frames_size_enums_as_symbols_and_preserve_late_type_errors() {
        let rows = 1024;
        let domain = crate::value::Domain::symbols("sym".into(), vec!["".into()]);
        let table = |first: Column| {
            Value::Table(Arc::new(
                Table::new(vec![
                    ("s".into(), first),
                    ("p".into(), Column::Ints(vec![1; rows].into())),
                    ("q".into(), Column::Ints(vec![2; rows].into())),
                ])
                .unwrap(),
            ))
        };
        let enums = table(Column::Enums(Arc::new(domain), vec![0; rows].into()));
        let symbols = table(Column::Symbols(vec!["".into(); rows].into()));
        let bytes = encode_frame(&symbols, 2, 3).unwrap();
        let size = bytes.len();
        assert_eq!(encode_limited(&enums, 2, 3, size), Ok(Some(bytes)));
        assert_eq!(encode_limited(&enums, 2, 3, size - 1), Ok(None));

        let legacy = table(Column::Guids(vec![[0; 16]; rows].into()));
        assert_eq!(encode_limited(&legacy, 2, 2, 10), Err("type"));
    }

    #[test]
    fn fixed_ranges_append_exact_little_endian_bytes_after_a_prefix() {
        let mut rng = fastrand::Rng::with_seed(19213);
        for tag in [1, 2, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
            let size = width(tag).unwrap();
            let mut raw = vec![0; 4099 * size];
            rng.fill(&mut raw);
            if tag == 1 {
                for b in &mut raw {
                    *b &= 1;
                }
            }
            let column = column_from(tag, &raw, true).unwrap();
            let mut out = vec![1, 2, 3];
            let mut want = out.clone();
            for range in [2..2, 7..8, 1..129, 128..4099, 4099..4099, 0..3] {
                want.extend_from_slice(&raw[range.start * size..range.end * size]);
                append_payload_range(&column, range, &mut out).unwrap();
                assert!(out == want, "tag {tag}");
            }
            assert!(append_payload_range(&column, 1..4100, &mut out).is_none());
            assert!(out == want);
        }

        let domain = crate::value::Domain::symbols("sym".into(), vec!["a".into()]);
        let column = Column::Enums(Arc::new(domain), vec![0, i32::MIN, 0].into());
        let mut out = Vec::new();
        append_payload_range(&column, 1..3, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 128, 0, 0, 0, 0]);
    }

    fn round_trip(value: Value) {
        let mut bytes = Vec::new();
        encode(&value, &mut bytes).unwrap();
        assert_eq!(decode_message(&bytes, true), Ok(Ok(value)));
    }

    #[test]
    fn values_round_trip() {
        round_trip(Value::Long(42));
        round_trip(Value::Vector(Column::Dates(vec![0, 9831].into())));
        round_trip(Value::List((vec![Value::Symbol("a".into()), Value::Vector(Column::Chars(b"xy".to_vec().into())), Value::Unit]).into()));
        for value in [
            Value::Guid([7; 16]), Value::Byte(9), Value::Short(-3), Value::Real(1.5), Value::Float(2.25),
            Value::Timestamp(5), Value::Month(-1), Value::Datetime(0.5), Value::Timespan(-9), Value::Minute(61),
            Value::Second(3601), Value::Time(1001),
        ] {
            round_trip(value.clone());
            round_trip(Value::Vector(Column::repeat(&value, 2).unwrap()));
        }
        let dict = Dict::new(Value::Vector(Column::Symbols(vec!["a".into()].into())), Value::Vector(Column::Longs(vec![1].into()))).unwrap();
        round_trip(Value::Dict(Arc::new(dict)));
        round_trip(Value::Function(Builtin::Sum));
        let table = Table::new(vec![("px".into(), Column::Longs(vec![1, 2].into()))]).unwrap();
        round_trip(Value::Table(Arc::new(table)));
        let Expr::Lambda(syntax) = parse("{[a] a+1}").unwrap().expr else { panic!() };
        round_trip(Value::Lambda(Arc::new(Lambda { syntax, namespace: ".stats".into() })));
    }

    #[test]
    fn wire_receipt_normalizes_like_atoms_and_keeps_stored_object_types() {
        let list = Value::List(vec![Value::Symbol("a".into()), Value::Symbol("b".into())].into());
        let vector = Value::Vector(Column::Symbols(vec!["a".into(), "b".into()].into()));
        let nested = |value| Value::List(vec![Value::Long(1), value].into());
        let mut bytes = Vec::new();
        encode(&nested(list.clone()), &mut bytes).unwrap();
        assert_eq!(decode_message(&bytes, true), Ok(Ok(nested(vector))));
        assert_eq!(decode(&bytes, true), Ok((nested(list), bytes.len())));
    }

    #[test]
    fn fixed_bytes_match_q() {
        let mut bytes = Vec::new();
        let Expr::Lambda(syntax) = parse("{x}").unwrap().expr else { panic!() };
        encode(&Value::Lambda(Arc::new(Lambda { syntax, namespace: ".".into() })), &mut bytes).unwrap();
        assert_eq!(bytes, [100, 0, 10, 0, 3, 0, 0, 0, b'{', b'x', b'}']);
        assert_eq!(encode_error("type"), b"\x80type\0");
        // Big-endian long vector of one item.
        assert_eq!(decode(&[7, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 5], false), Ok((Value::Vector(Column::Longs(vec![5].into())), 14)));
    }

    #[test]
    fn extended_headers_preserve_byte_order_and_capability_boundaries() {
        let mut bytes = Vec::new();
        assert_eq!(list_header(4, Attr::Sorted, 1 << 31, 5, &mut bytes), Err("limit"));
        list_header(4, Attr::Sorted, 1 << 31, 6, &mut bytes).unwrap();
        assert_eq!(bytes, [4, 1, 0, 0, 0, 128]);
        bytes.clear();
        list_header(4, Attr::Sorted, 1 << 32, 6, &mut bytes).unwrap();
        assert_eq!(bytes, [4, 129, 0, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(list_header(4, Attr::None, LARGE_LIMIT, 6, &mut bytes), Err("limit"));
        for little in [true, false] {
            let mut header = [u8::from(little), 2, 0, 0, 0, 0, 0, 0];
            write_length(&mut header, 0xab_12345678).unwrap();
            assert_eq!(header[3], 0xab);
            assert_eq!(frame_length(&header).ok(), usize::try_from(0xab_12345678_u64).ok());
            assert!(write_length(&mut header, LARGE_LIMIT).is_err());
            let mut value = vec![4, 0x80];
            value.extend(if little { 1u64.to_le_bytes() } else { 1u64.to_be_bytes() });
            value.push(42);
            assert_eq!(decode_message(&value, little), Ok(Ok(Value::Vector(Column::Bytes(vec![42].into())))));
            let mut compressed = vec![u8::from(little), 2, 2, 0, 0, 0, 0, 0];
            write_length(&mut compressed, 19).unwrap();
            compressed.extend(if little { 10u64.to_le_bytes() } else { 10u64.to_be_bytes() });
            compressed.extend([0, 0xfc, 42]);
            let plain = decompress(&compressed).unwrap();
            assert_eq!(frame_flags(&plain), Ok((little, false)));
            assert_eq!(decode_message(&plain[8..], little), Ok(Ok(Value::Byte(42))));
        }
    }

    #[test]
    fn appended_symbols_reserve_space_only_for_complete_names() {
        let prefix = Sym::new("prefix");
        let mut names = vec![prefix];
        let mut bytes = b"\xff\0\0".repeat(4256);
        let end = bytes.len();
        bytes.extend([b'!'; 8192]);
        assert_eq!(append_symbols(&bytes, &mut names), end);
        assert_eq!(names[0], prefix);
        assert_eq!(names.len(), 8513);
        for pair in names[1..].as_chunks::<2>().0 {
            assert_eq!(pair[0].as_bytes(), &[0xff]);
            assert!(pair[1].as_bytes().is_empty());
        }
        assert!(names.capacity() <= names.len() + 256);
        let mut incomplete = Vec::new();
        assert_eq!(append_symbols(&bytes[end..], &mut incomplete), 0);
        assert_eq!(incomplete.capacity(), 0);
    }

    #[test]
    fn truncation_is_distinguished_from_invalid_input() {
        assert_eq!(decode(&[7, 0, 9, 0, 0, 0, 1], true), Err(DecodeError::Truncated));
        assert_eq!(decode(&[0x70], true), Err(DecodeError::Invalid("type")));
        let (values, end, error) = decode_all(&[0xf9, 1, 0, 0, 0, 0, 0, 0, 0, 0xf9, 2, 0], true);
        assert_eq!((values, end, error), (vec![Value::Long(1)], 9, Some(DecodeError::Truncated)));
    }
}
