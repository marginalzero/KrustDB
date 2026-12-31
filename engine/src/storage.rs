//! q object files.
//!
//! A sequential file is `ff`, a byte-order marker and one encoded value.
//! Symbol vectors use this form; enumeration domains such as `sym` may have
//! more symbols appended after the declared count. A flat file is `fe 20`,
//! the element type and an attribute, padded to 16 bytes, then fixed-width
//! items. An enumerated column has the domain name in its header and holds
//! 32-bit indices into that domain.
mod graph;
pub(crate) mod family;

use crate::{
    Column, Value,
    codec::{self, DecodeError},
    index_image,
    fs::{FileSystem, RealFs},
    items::{Attr, Items, Region},
    sym::Sym,
};
use std::{io, path::Path, sync::Arc};

/// The bytes of an empty, appendable symbol file.
pub(crate) const EMPTY_SYMBOLS: [u8; 8] = [0xff, 1, 11, 0, 0, 0, 0, 0];

fn canonical_symbols_match(bytes: &[u8], expected: &[Sym]) -> bool {
    let Some(body) = bytes.strip_prefix(&EMPTY_SYMBOLS) else {
        return false;
    };
    let mut names = body.split_inclusive(|&byte| byte == 0);
    expected.iter().all(|symbol| {
        names.next().and_then(|name| name.strip_suffix(&[0])) == Some(symbol.as_bytes())
    }) && names.next().is_none()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn decode_error(error: DecodeError) -> io::Error {
    match error {
        DecodeError::Truncated => io::ErrorKind::UnexpectedEof.into(),
        DecodeError::Invalid(_) => invalid("unsupported or malformed q object"),
    }
}

pub(crate) struct NestedImage {
    pub main: Vec<u8>,
    pub cells: Vec<u8>,
    pub symbols: Option<Vec<u8>>,
}

pub(crate) fn uses_mapped_symbols(items: &[Value]) -> bool {
    fn has_names(v: &Value) -> bool {
        match v {
            Value::Enum(d, _) | Value::Vector(Column::Enums(d, _)) => !d.name.is_null(),
            Value::Symbol(s) => !s.as_bytes().is_empty(),
            Value::Vector(Column::Symbols(v)) => v.iter().any(|s| !s.as_bytes().is_empty()),
            Value::List(v) | Value::Vector(Column::Mixed(v)) => v.iter().any(has_names),
            Value::Dict(d) => has_names(d.keys()) || has_names(d.values()),
            Value::Lambda(f) => f.namespace != "." && !f.namespace.is_empty(),
            Value::Projection(p) => has_names(&p.function) || p.args.iter().flatten().any(has_names),
            Value::Composition(values) => values.iter().any(has_names),
            Value::Derived(_, f) => has_names(f),
            Value::Table(t) => t.columns().iter().any(|(name, c)| !name.is_empty() || has_names(&Value::column(c.clone()))),
            _ => false,
        }
    }
    items.iter().any(has_names)
}

pub(crate) fn nested_image(items: &[Value], attr: Attr) -> Option<NestedImage> {
    graph::encode(items, attr).or_else(|| encode_nested(items, attr)
        .map(|(main,cells)| NestedImage { main, cells, symbols:None }))
}

/// Encode a homogeneous column using the flat end-offset/companion layout.
pub fn encode_nested(items: &[Value], attr: Attr) -> Option<(Vec<u8>, Vec<u8>)> {
    let first = match items.first() {
        Some(Value::Vector(c)) => c.type_code(),
        _ => return None,
    };
    if first == 11 || first == 20 || codec::width(first as u8).is_none() {
        return None;
    }
    let mut main = vec![0xfe, 0x20, 77 + first as u8, attr.code(), 0, 0, 0, 0];
    /*
     * Like a flat vector, the count is stated only with an attribute that
     * carries an index image; nested files carry none, so it is zero.
     */
    main.extend([0; 8]);
    let (mut data, mut end) = (Vec::new(), 0u64);
    for item in items {
        let Value::Vector(column) = item else { return None };
        if column.type_code() != first {
            return None;
        }
        codec::append_payload(column, &mut data)?;
        end += column.len() as u64;
        main.extend(end.to_le_bytes());
    }
    Some((main, data))
}

/// The general column of a nested main file's `ends` and its companion
/// file's `data`, each item a vector of type `child`.
pub fn decode_nested(child: u8, ends: &[u8], data: &[u8]) -> io::Result<Value> {
    nested_rows(child, ends, data.len(), |range| {
        codec::column_from(child, &data[range], true).ok_or_else(|| invalid("invalid nested item"))
    })
}

fn nested_rows(child: u8, ends: &[u8], data_len: usize,
    mut column: impl FnMut(std::ops::Range<usize>) -> io::Result<Column>) -> io::Result<Value> {
    let width = codec::width(child).ok_or_else(|| invalid("unsupported nested vector type"))?;
    let (words, tail) = ends.as_chunks::<8>();
    if !tail.is_empty() { return Err(invalid("partial nested offset")); }
    let mut items = Vec::with_capacity(words.len());
    let mut start = 0usize;
    for word in words {
        let end = usize::try_from(u64::from_le_bytes(*word)).ok()
            .and_then(|n| n.checked_mul(width)).filter(|&e| e >= start && e <= data_len)
            .ok_or_else(|| invalid("invalid nested item range"))?;
        items.push(Value::Vector(column(start..end)?));
        start = end;
    }
    Ok(Value::List(items.into()))
}

/// Serialize a standalone q object.
pub fn encode(value: &Value) -> io::Result<Vec<u8>> {
    if let Value::Vector(Column::Enums(domain, indices)) = value {
        return encode_enumerated(domain.name.as_bytes(), indices);
    }
    if let Value::Vector(column) = value
        && let Some(width) = codec::width(column.type_code() as u8)
    {
        /*
         * Unique, parted and grouped files state their count in the header
         * and carry an index image after the items.
         */
        let attr = column.attr();
        let mut bytes = Vec::new();
        let size = column.len().checked_mul(width).and_then(|n| n.checked_add(16)).ok_or_else(|| invalid("column size overflow"))?;
        bytes.try_reserve_exact(size).map_err(io::Error::other)?;
        bytes.extend([0xfe, 0x20, column.type_code() as u8, attr.code()]);
        bytes.extend([0; 4]);
        if attr.code() >= 2 {
            bytes.extend((column.len() as u64).to_le_bytes());
            let items = codec::payload(column).ok_or_else(|| invalid("column exceeds memory limit"))?;
            index_image::write(&mut bytes, column.type_code() as u8, &items, width, None, attr.code())?;
        } else {
            bytes.extend([0; 8]);
            codec::append_payload(column, &mut bytes).ok_or_else(|| invalid("column exceeds memory limit"))?;
        }
        return Ok(bytes);
    }
    if matches!(value, Value::Disk(_)) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "this value has no single-file form"));
    }
    let mut bytes = vec![0xff, 1];
    codec::encode(value, &mut bytes).map_err(|_| io::Error::new(io::ErrorKind::Unsupported, "this value has no file form"))?;
    /*
     * q writes a symbol vector's count as 0 and reads symbols to the end
     * of the file, so more can be appended in place.
     */
    if let Value::Vector(Column::Symbols(_)) = value {
        bytes[4..8].fill(0);
    }
    Ok(bytes)
}

/// An enumerated column: a 4096-byte header naming the domain, then the
/// 32-bit indices, as q writes splayed symbol columns.
fn encode_enumerated(name: &[u8], indices: &Items<i32>) -> io::Result<Vec<u8>> {
    if name.contains(&0) { return Err(invalid("NUL in enumeration domain")); }
    if name.len() + 1 > 0xff0 - 16 {
        return Err(invalid("enumeration domain name too long"));
    }
    let attr = indices.attr().code();
    let mut bytes = vec![0u8; 4096];
    bytes[..2].copy_from_slice(&[0xfd, 0x20]);
    bytes[16..16 + name.len()].copy_from_slice(name);
    bytes[0xff0..0xff4].copy_from_slice(&[0xfd, 0, 20, attr]);
    let data: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    if attr >= 2 {
        bytes[4088..4096].copy_from_slice(&(indices.len() as u64).to_le_bytes());
        index_image::write(&mut bytes, 20, &data, 4, Some(0), attr)?;
    } else {
        bytes.extend(data);
    }
    Ok(bytes)
}

/// A stored column before enumerations are resolved.
#[derive(Debug, PartialEq, Eq)]
pub enum Stored {
    Value(Value),
    /// Indices into the domain in the database root. The name is a reversible `Sym::name_key`.
    Enumerated { domain: String, indices: Items<i32> },
}

/// The header length, element type and attribute of a flat or enumerated
/// file, from its first bytes.
fn flat_header(bytes: &[u8]) -> io::Result<(usize, u8, u8, Option<String>)> {
    match bytes {
        [0xfe, 0x20, tag, attribute, ..] => Ok((16, *tag, *attribute, None)),
        [0xff, 0x20, ..] => {
            let header = bytes.get(..16).ok_or(io::ErrorKind::UnexpectedEof)?;
            Ok((16, header[8], header[10], None))
        }
        // A wide enumeration header: the domain name at 16, the type at 0xff2.
        [0xfd, 0x20, ..] => {
            let header = bytes.get(..4096).ok_or(io::ErrorKind::UnexpectedEof)?;
            let domain = if header[0xff2] == 20 {
                let field = &header[16..0xff0];
                let end = field.iter().position(|&b| b == 0).ok_or_else(|| invalid("unterminated enum domain"))?;
                Some(Sym::from_bytes(&field[..end]).name_key().into_owned())
            } else { None };
            Ok((4096, header[0xff2], header[0xff3], domain))
        }
        /*
         * A compact enumeration header: `fe`, the domain name and NUL, padded
         * so that a 16-byte flat header follows on an 8-byte boundary.
         */
        [marker @ (0xfe | 0xff), first, ..] if first.is_ascii_alphabetic() || *first == b'.' || *first >= 128 => {
            let end = bytes[1..].iter().position(|&b| b == 0).ok_or(io::ErrorKind::UnexpectedEof)? + 1;
            let domain = Sym::from_bytes(&bytes[1..end]).name_key().into_owned();
            let n = end - 1;
            let (length, attr_offset) = if *marker == 0xff {
                (16 + (n.saturating_sub(5) & !3), 6)
            } else {
                (16 + ((n + 6) & !7), 13)
            };
            let header = bytes.get(..length).ok_or(io::ErrorKind::UnexpectedEof)?;
            Ok((length, 20, header[length - attr_offset], Some(domain)))
        }
        _ => Err(invalid("unknown or unsupported q object file header")),
    }
}

/// Attributed columns record the number of items before their index trailer.
fn fixed_count(header: &[u8], start: usize, attr: u8, width: usize, length: u64) -> io::Result<usize> {
    let payload = length.checked_sub(start as u64).ok_or(io::ErrorKind::UnexpectedEof)?;
    let count = if attr >= 2 {
        let header = header.get(..start).ok_or(io::ErrorKind::UnexpectedEof)?;
        let n = if header[0] == 0xff {
            u64::from(u32::from_le_bytes(header[start - 4..].try_into().expect("four-byte count")))
        } else {
            u64::from_le_bytes(header[start - 8..].try_into().expect("eight-byte count"))
        };
        if n > payload / width as u64 { return Err(invalid("attributed vector extends past the file")); }
        n
    } else {
        if !payload.is_multiple_of(width as u64) { return Err(invalid("partial element in flat vector")); }
        payload / width as u64
    };
    usize::try_from(count).map_err(|_| invalid("column too large"))
}

/// Decode a column or object file held in memory.
pub fn decode_stored(bytes: &[u8]) -> io::Result<Stored> {
    decode_region(Arc::new(bytes.to_vec()))
}

/// Decode a sequential object: one encoded value after `ff` and the
/// byte-order marker.
fn decode_sequential(bytes: &[u8]) -> io::Result<Value> {
    let little = match bytes[1] {
        0 => false,
        1 => true,
        _ => return Err(invalid("invalid byte-order marker")),
    };
    let body = &bytes[2..];
    let (value, used) = codec::decode(body, little).map_err(decode_error)?;
    let mut rest = &body[used..];
    let value = match value {
        // A domain file may have symbols appended after its count.
        Value::Vector(Column::Symbols(mut symbols)) => {
            if !rest.is_empty() {
                let used = codec::append_symbols(rest, symbols.make_mut());
                rest = &rest[used..];
            }
            Value::Vector(Column::Symbols(symbols))
        }
        // A log is a general list followed by appended records.
        Value::List(mut items) => {
            let (more, end, error) = codec::decode_all(rest, little);
            if let Some(error) = error { return Err(decode_error(error)); }
            items.make_mut().extend(more);
            rest = &rest[end..];
            Value::List(items)
        }
        value => value,
    };
    if !rest.is_empty() {
        return Err(invalid("trailing data after object"));
    }
    Ok(value)
}

/// Decode a file's bytes. A fixed-width vector becomes a view into the
/// region, which stays alive as long as the vector does.
pub fn decode_region(region: Arc<dyn Region>) -> io::Result<Stored> {
    let bytes = region.bytes();
    if let [0xff, 0 | 1, ..] = bytes {
        return decode_sequential(bytes).map(Stored::Value);
    }
    if bytes.len() < 3 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let (header, tag, attribute, domain) = flat_header(bytes)?;
    let attr = Attr::from_code(attribute).ok_or_else(|| invalid("invalid attribute"))?;
    if (tag == 20) != domain.is_some() {
        return Err(invalid("unsupported flat vector type"));
    }
    let width = codec::width(tag).ok_or_else(|| invalid("unsupported flat vector type"))?;
    let count = fixed_count(bytes, header, attribute, width, bytes.len() as u64)?;
    if let Some(domain) = domain {
        let indices = Items::<i32>::mapped(region, header, count).with_attr(attr);
        return Ok(Stored::Enumerated { domain, indices });
    }
    Ok(Stored::Value(Value::Vector(mapped_column(tag, region, header, count)?.with_attr(attr))))
}

/// The caller has validated the complete byte range in the region. All fixed
/// columns use the same representation for a flat file and for a nested row.
fn mapped_column(tag: u8, region: Arc<dyn Region>, offset: usize, count: usize) -> io::Result<Column> {
    if cfg!(target_endian = "big") {
        let width = codec::width(tag).ok_or_else(|| invalid("unsupported flat vector type"))?;
        return codec::column_from(tag, &region.bytes()[offset..offset + count * width], true)
            .ok_or_else(|| invalid("invalid flat vector"));
    }
    Ok(match tag {
        // Booleans are copied: a byte other than 0 or 1 is not a bool.
        1 => Column::Bools(region.bytes()[offset..offset + count].iter().map(|&b| b != 0).collect()),
        2 => Column::Guids(Items::mapped(region, offset, count)),
        4 => Column::Bytes(Items::mapped(region, offset, count)),
        5 => Column::Shorts(Items::mapped(region, offset, count)),
        6 => Column::Ints(Items::mapped(region, offset, count)),
        7 => Column::Longs(Items::mapped(region, offset, count)),
        8 => Column::Reals(Items::mapped(region, offset, count)),
        9 => Column::Floats(Items::mapped(region, offset, count)),
        10 => Column::Chars(Items::mapped(region, offset, count)),
        12 => Column::Timestamps(Items::mapped(region, offset, count)),
        13 => Column::Months(Items::mapped(region, offset, count)),
        14 => Column::Dates(Items::mapped(region, offset, count)),
        15 => Column::Datetimes(Items::mapped(region, offset, count)),
        16 => Column::Timespans(Items::mapped(region, offset, count)),
        17 => Column::Minutes(Items::mapped(region, offset, count)),
        18 => Column::Seconds(Items::mapped(region, offset, count)),
        19 => Column::Times(Items::mapped(region, offset, count)),
        _ => return Err(invalid("unsupported flat vector type")),
    })
}

/// Map a column or object file and decode it. A compressed file is
/// decoded first; an encrypted one needs [`load_stored_keyed`].
pub fn load_stored_in(fs: &mut dyn FileSystem, path: &Path) -> io::Result<Stored> {
    load_stored_keyed(fs, path, None)
}

/// [`load_stored_in`] with the master key for encrypted files.
pub fn load_stored_keyed(fs: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>) -> io::Result<Stored> {
    load_object(fs, path, key, None)
}

type Bindings = std::collections::HashMap<String, Value>;

struct GraphFiles<'a> {
    fs: &'a mut dyn FileSystem,
    key: Option<&'a crate::encoded::Key>,
    path: &'a Path,
    dictionary: &'a Path,
    root: Option<&'a Path>,
    globals: Option<&'a Bindings>,
    names: Option<Items<Sym>>,
    domains: std::collections::HashMap<Sym, Arc<crate::Domain>>,
}

impl GraphFiles<'_> {
    fn symbols(&mut self, path: &Path) -> io::Result<Items<Sym>> {
        let image = crate::encoded::map(self.fs, path, self.key)?;
        match decode_region(image)? {
            Stored::Value(Value::Vector(Column::Symbols(symbols))) => Ok(symbols),
            _ => Err(invalid("expected a stored symbol dictionary")),
        }
    }
}

impl graph::Resources for GraphFiles<'_> {
    fn symbol(&mut self, index: i64) -> io::Result<Sym> {
        if self.names.is_none() { self.names = Some(self.symbols(self.dictionary)?); }
        usize::try_from(index).ok().and_then(|i| self.names.as_ref()?.get(i).copied())
            .ok_or_else(|| invalid("invalid mapped symbol index"))
    }

    fn domain(&mut self, name: Sym) -> io::Result<Arc<crate::Domain>> {
        if let Some(d) = self.domains.get(&name) { return Ok(Arc::clone(d)); }
        let name_key = name.name_key();
        let component = crate::eval::column_component(&name_key).map_err(|_| invalid("invalid enum domain name"))?;
        let mut candidate = self.root.or_else(|| self.path.parent());
        let mut symbols = None;
        while let Some(dir) = candidate {
            let path = dir.join(&component);
            if path != self.path {
                match self.symbols(&path) {
                    Ok(found) => { symbols = Some(found); break; }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            candidate = if self.root.is_some() { None } else { dir.parent() };
        }
        let symbols = match symbols {
            Some(s) => s,
            None => match self.globals.and_then(|g| g.get(name_key.as_ref())) {
                Some(Value::Vector(Column::Symbols(s))) => s.clone(),
                Some(_) => return Err(invalid("enum domain binding is not a symbol vector")),
                None => return Err(io::Error::new(io::ErrorKind::NotFound, format!("missing enum domain {name}"))),
            }
        };
        let domain = Arc::new(crate::Domain::from_items(name, symbols));
        self.domains.insert(name, Arc::clone(&domain));
        Ok(domain)
    }
}

pub(crate) fn load_object(fs: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>,
    globals: Option<&Bindings>) -> io::Result<Stored> {
    open_object(fs, path, key, globals)?.decode()
}

/// A self-contained object is coherent once its single mapping has been
/// acquired. Objects with companions need the consistency checks in `family::read`.
pub(crate) enum Object {
    Single(Arc<dyn Region>),
    Family(Stored),
}

impl Object {
    fn decode(self) -> io::Result<Stored> {
        match self {
            Self::Single(region) => decode_region(region),
            Self::Family(stored) => Ok(stored),
        }
    }

    pub(crate) fn into_value(self) -> io::Result<Value> {
        match self.decode()? {
            Stored::Value(value) => Ok(value),
            Stored::Enumerated { .. } => Err(invalid("an enumerated vector needs its domain")),
        }
    }

    /// Only an exact match permits reuse. Decode appends, noncanonical
    /// headers and malformed input from this same mapping as usual.
    pub(crate) fn matches_symbols(&self, expected: &[Sym]) -> bool {
        matches!(self, Self::Single(region) if canonical_symbols_match(region.bytes(), expected))
    }
}

pub(crate) fn open_object(
    fs: &mut dyn FileSystem,
    path: &Path,
    key: Option<&crate::encoded::Key>,
    globals: Option<&Bindings>,
) -> io::Result<Object> {
    family::recover(fs, family::parent(path))?;
    let region = crate::encoded::map(fs, path, key)?;
    let bytes = region.bytes();
    if !graph::root(bytes) && !matches!(bytes, [0xfe, 0x20, tag @ 78..=96, _, ..] if *tag != 88) {
        return Ok(Object::Single(region));
    }
    drop(region);
    family::read(fs, path, |files| {
        load_with_catalog(files, path, key, None, globals, &mut false)
    })
    .map(Object::Family)
}

/// Resolve embedded enum names in the catalog that owns the column. A direct
/// file open can search ancestors when the caller has no catalog root.
pub(crate) fn load_with_catalog(fs: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>,
    root: Option<&Path>, globals: Option<&Bindings>, used: &mut bool) -> io::Result<Stored> {
    load_selected(fs, path, key, root, globals, used, None)
}

pub(crate) fn load_selected(fs: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>,
    root: Option<&Path>, globals: Option<&Bindings>, used: &mut bool, row: Option<&mut i64>) -> io::Result<Stored> {
    let region = crate::encoded::map_selected(fs, path, key, row)?;
    if graph::root(region.bytes()) {
        let mut companion = path.as_os_str().to_owned();
        companion.push("#");
        let side = crate::encoded::map(fs, Path::new(&companion), key)?;
        companion.push("#");
        let mut files = GraphFiles { fs, key, path, dictionary: Path::new(&companion), root, globals, names: None, domains: Default::default() };
        let value = graph::decode(region.bytes(), &side, &mut files)?;
        *used = files.names.is_some();
        return Ok(Stored::Value(value));
    }
    // A nested column: offsets here, the items' data in `path#`.
    if let [0xfe, 0x20, tag @ 78..=96, attribute, ..] = *region.bytes() && tag != 88 {
        let bytes = region.bytes();
        let ends = bytes.get(16..).ok_or(io::ErrorKind::UnexpectedEof)?;
        let mut companion = path.as_os_str().to_owned();
        companion.push("#");
        let data = crate::encoded::map(fs, Path::new(&companion), key)?;
        let child = tag - 77;
        let width = codec::width(child).ok_or_else(|| invalid("unsupported nested vector type"))?;
        let rows = nested_rows(child, ends, data.bytes().len(), |range|
            mapped_column(child, Arc::clone(&data), range.start, range.len() / width))?;
        let Value::List(items) = rows else { unreachable!() };
        let attr = Attr::from_code(attribute).unwrap_or_default();
        let items = if crate::table::list_has(&items, attr) { items.with_attr(attr) } else { items };
        return Ok(Stored::Value(Value::List(items)));
    }
    decode_region(region)
}

/// Decode an object file that needs no enumeration domain.
pub fn decode(bytes: &[u8]) -> io::Result<Value> {
    match decode_stored(bytes)? {
        Stored::Value(value) => Ok(value),
        Stored::Enumerated { .. } => Err(invalid("an enumerated vector needs its domain")),
    }
}

/// The number of items in a flat or enumerated column, from its header and
/// file length.
pub fn flat_count(header: &[u8], len: u64) -> io::Result<usize> {
    let (header_len, tag, attribute, domain) = flat_header(header)?;
    if tag == 77 && graph::root(header) && matches!(header[4081], 0 | 1) {
        let n = len.checked_sub(4096).filter(|n| n.is_multiple_of(8)).ok_or_else(|| invalid("invalid mapped root extent"))?;
        return usize::try_from(n / 8).map_err(|_| invalid("column too large"));
    }
    let width = codec::width(tag).filter(|_| (tag == 20) == domain.is_some()).ok_or_else(|| invalid("not a flat column"))?;
    Attr::from_code(attribute).ok_or_else(|| invalid("invalid attribute"))?;
    fixed_count(header, header_len, attribute, width, len)
}

/// Atomically replace one file, then sync its parent directory.
pub fn save_value_in(fs: &mut dyn FileSystem, path: &Path, value: &Value) -> io::Result<()> {
    family::write(fs, path, value, None, None, None, None)
}

/// Load an object file. Fixed-width vectors stay mapped.
pub fn load_value_in(fs: &mut dyn FileSystem, path: &Path) -> io::Result<Value> {
    load_value_keyed(fs, path, None)
}

/// [`load_value_in`] with the master key for encrypted files.
pub fn load_value_keyed(fs: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>) -> io::Result<Value> {
    open_object(fs, path, key, None)?.into_value()
}

/// `save_value_in` on the local filesystem.
pub fn save_value(path: &Path, value: &Value) -> io::Result<()> {
    save_value_in(&mut RealFs::new(), path, value)
}

/// `load_value_in` on the local filesystem. An already-open descriptor stays
/// on the same file through atomic renames.
pub fn load_value(path: &Path) -> io::Result<Value> {
    load_value_in(&mut RealFs::new(), path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fault, SimFs};

    #[test]
    fn declared_symbol_attributes_survive_only_without_appends() {
        let mut bytes = b"\xff\x01\x0b\x01\x02\0\0\0\0a\0".to_vec();
        let symbols = |bytes: &[u8]| {
            let Value::Vector(Column::Symbols(items)) = decode(bytes).unwrap() else {
                panic!()
            };
            items
        };
        assert_eq!(symbols(&bytes).attr(), Attr::Sorted);
        let mut expected = vec![Sym::new(""), Sym::new("a")];
        for i in 0..513 {
            let word = if i == 31 {
                vec![0xfe; 4097]
            } else {
                vec![0xff; i % 4]
            };
            bytes.extend_from_slice(&word);
            bytes.push(0);
            expected.push(Sym::from_bytes(&word));
        }
        let items = symbols(&bytes);
        assert_eq!(&items[..], expected);
        assert_eq!(items.attr(), Attr::None);
        bytes.extend_from_slice(b"partial");
        assert_eq!(
            decode(&bytes).unwrap_err().to_string(),
            "trailing data after object"
        );
    }

    #[test]
    fn canonical_symbols_match_only_complete_byte_spellings() {
        let empty = Sym::new("");
        let a = Sym::new("a");
        let raw = Sym::from_bytes(b"\xff");
        let names = [empty, a, raw, a];
        let value = Value::Vector(Column::Symbols(names.to_vec().into()));
        let bytes = encode(&value).unwrap();
        assert!(canonical_symbols_match(&bytes, &names));
        assert!(canonical_symbols_match(&bytes[..8], &[]));
        for end in 0..bytes.len() {
            assert!(!canonical_symbols_match(&bytes[..end], &names));
        }
        for i in 0..bytes.len() {
            let mut altered = bytes.clone();
            altered[i] ^= 1;
            assert!(!canonical_symbols_match(&altered, &names));
        }
        assert!(!canonical_symbols_match(&bytes, &names[..3]));
        assert!(!canonical_symbols_match(&bytes, &[a, empty, raw, a]));
        let joined = Sym::from_bytes(b"a\0\xff");
        assert!(!canonical_symbols_match(&bytes, &[empty, joined, a]));
    }

    #[test]
    fn failure_after_a_partial_write_preserves_the_previous_file() {
        let mut disk = SimFs::new();
        let path = Path::new("prices");
        save_value_in(&mut disk, path, &Value::Long(42)).unwrap();
        disk.fail_next(Fault::Write { accept: 5 });
        let error = save_value_in(&mut disk, path, &Value::Vector(Column::Longs(vec![4, 5].into()))).unwrap_err();
        assert_eq!(error.to_string(), "injected write failure");
        assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(42));
        assert_eq!(disk.list(Path::new("/")).unwrap(), ["prices"]);
    }

    #[test]
    fn a_failed_real_write_removes_its_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prices");
        save_value(&path, &Value::Long(42)).unwrap();
        let mut disk = crate::fs::Faulty::new(RealFs::new());
        disk.fail_next(Fault::Write { accept: 3 });
        let error = save_value_in(&mut disk, &path, &Value::Long(7)).unwrap_err();
        assert_eq!(error.to_string(), "injected write failure");
        assert_eq!(load_value(&path).unwrap(), Value::Long(42));
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn file_images_match_q() {
        // Section 5 fixture: a char vector is flat.
        let hello = encode(&Value::Vector(Column::Chars(b"hello".to_vec().into()))).unwrap();
        assert_eq!(hello, [&[0xfe, 0x20, 0x0a, 0][..], &[0; 12], b"hello"].concat());
        /*
         * A symbol vector is sequential with a zero count, as q writes it
         * (25-files-io), and a domain may grow past its count.
         */
        let mut sym = encode(&Value::Vector(Column::Symbols(vec!["A".into()].into()))).unwrap();
        assert_eq!(sym, [0xff, 1, 11, 0, 0, 0, 0, 0, b'A', 0]);
        sym.extend(b"B\0");
        assert_eq!(decode(&sym).unwrap(), Value::Vector(Column::Symbols(vec!["A".into(), "B".into()].into())));
        // An empty general list is the eight-byte log header.
        assert_eq!(encode(&Value::List(vec![].into())).unwrap(), [0xff, 1, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn enum_headers_preserve_domain_bytes_and_use_the_file_length_for_alignment() {
        for first in [0x80, 0xff] {
            let name = [first; 10];
            let encoded = encode_enumerated(&name, &vec![0].into()).unwrap();
            assert_eq!(&encoded[16..27], &[name.as_slice(), &[0]].concat());
            let mut compact = vec![0xfe];
            compact.extend(name);
            compact.resize(16, 0);
            compact.extend([0xfd, 0, 20, 0, 0, 0, 0, 0]);
            compact.extend(1u64.to_le_bytes());
            compact.extend(0i32.to_le_bytes());
            for bytes in [&encoded, &compact] {
                let Stored::Enumerated { domain, indices } = decode_stored(bytes).unwrap() else { panic!("missing enumeration"); };
                assert_eq!(Sym::from_name_key(&domain).as_bytes(), name);
                assert_eq!(&indices[..], &[0]);
                assert_eq!(flat_count(bytes, bytes.len() as u64).unwrap(), 1);
            }
        }
    }

    #[test]
    fn legacy_flat_and_named_enum_files_decode_their_32_bit_headers() {
        let mut bytes = vec![0xff, 0x20, 0, 0, 0, 0, 0, 0, 6, 0, 2, 0, 2, 0, 0, 0];
        bytes.extend(7i32.to_le_bytes());
        bytes.extend(42i32.to_le_bytes());
        bytes.extend([0; 8]); // index trailer
        assert_eq!(decode(&bytes).unwrap(), Value::Vector(Column::Ints(vec![7,42].into()).with_attr(Attr::Unique)));
        assert_eq!(flat_count(&bytes[..16], bytes.len() as u64).unwrap(), 2);
        assert!(flat_count(&bytes[..16], 20).is_err());
        let mut enums = vec![0xff, b's', b'y', b'm', 0, 0, 0, 0, 20, 0, 2, 0, 2, 0, 0, 0];
        enums.extend(1i32.to_le_bytes());
        enums.extend(0i32.to_le_bytes());
        let Stored::Enumerated { domain, indices } = decode_stored(&enums).unwrap() else { panic!("missing enumeration"); };
        assert_eq!(domain, "sym");
        assert_eq!(&indices[..], &[1,0]);
        assert_eq!(indices.attr(), Attr::Unique);
        bytes[10] = 0;
        bytes.pop();
        assert!(decode(&bytes).is_err());
        assert!(flat_count(&bytes[..16], bytes.len() as u64).is_err());
    }

    #[test]
    fn enumerated_columns_name_their_domain() {
        let mut compact = vec![0xfe, b's', b'y', b'm', 0, 0, 0, 0, 0xfd, 0, 20, 0, 0, 0, 0, 0];
        compact.extend(2u64.to_le_bytes());
        compact.extend([1, 0, 0, 0, 0, 0, 0, 0]);
        let expected = Stored::Enumerated { domain: "sym".into(), indices: vec![1, 0].into() };
        let _ = Sym::new("sym");
        assert_eq!(decode_stored(&compact).unwrap(), expected);
        assert_eq!(flat_count(&compact, compact.len() as u64).unwrap(), 2);
        let mut wide = vec![0; 4096];
        wide[..2].copy_from_slice(&[0xfd, 0x20]);
        wide[16..20].copy_from_slice(b"sym\0");
        wide[0xff0..0xff4].copy_from_slice(&[0xfd, 0, 20, 0]);
        wide.extend([1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(decode_stored(&wide).unwrap(), expected);
        assert!(decode(&compact).is_err());
    }
}

#[cfg(test)]
mod nested_offsets {
    use super::*;

    #[test]
    fn native_nested_rows_keep_their_companion_after_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("c");
        let side = tmp.path().join("c#");
        let rows = [vec![], vec![17i64, -1], vec![], vec![42]]
            .map(|v| Value::Vector(Column::Longs(v.into())));
        let (main, cells) = encode_nested(&rows, Attr::None).unwrap();
        std::fs::write(&path, &main).unwrap();
        std::fs::write(&side, &cells).unwrap();
        let Value::List(old) = load_value(&path).unwrap() else { panic!("expected rows") };
        let mut files = RealFs::new();
        crate::fs::publish(&mut files, &side, &vec![0; cells.len()]).unwrap();
        assert_eq!(&old[..], &rows[..]);
        let Value::Vector(Column::Longs(last)) = &old[3] else { panic!("expected longs") };
        #[cfg(target_endian = "little")]
        assert!(last.is_mapped());
        assert_eq!(last[0], 42);
        assert_ne!(load_value(&path).unwrap(), Value::List(old));
    }

    #[test]
    fn rejects_partial_descending_and_out_of_bounds_offsets() {
        let word = |n: u64| n.to_le_bytes();
        for ends in [vec![0; 7], [word(2), word(1)].concat(), word(3).to_vec(), word(u64::MAX).to_vec()] {
            assert_eq!(decode_nested(7, &ends, &[0; 16]).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }
}
