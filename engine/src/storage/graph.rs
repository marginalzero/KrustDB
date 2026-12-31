//! Type-77 q object images with fixed-width atom and vector cells.
use super::{Attr, Column, Sym, Value, codec, index_image, invalid};
use std::{collections::HashMap, io, sync::Arc};
use super::Region;

const PAGE: usize = 4096;
const MASK: u64 = (1 << 56) - 1;

fn header(tag: u8, attr: u8) -> Vec<u8> {
    let mut bytes = vec![0; PAGE];
    bytes[..2].copy_from_slice(&[0xfd, 0x20]);
    bytes[4080..4084].copy_from_slice(&[0xfd, 0, tag, attr]);
    bytes
}

pub(super) fn root(bytes: &[u8]) -> bool {
    bytes.len() >= PAGE && bytes.starts_with(&[0xfd, 0x20]) && bytes[4082] == 77
}

pub(super) fn encode(items: &[Value], attr: Attr) -> Option<super::NestedImage> {
    if attr.code() > 1 {
        return None;
    }
    let mut main = header(77, attr.code());
    main[4081] = 1;
    let data = header(4, 0);
    let mut writer = Writer { data, names: Vec::new(), ids: HashMap::new() };
    writer.references(items.iter(), &mut main, 0)?;
    let Writer { data, names, .. } = writer;
    let symbols = if names.is_empty() {
        None
    } else {
        Some(super::encode(&Value::Vector(Column::Symbols(names.into()))).ok()?)
    };
    Some(super::NestedImage {
        main,
        cells: data,
        symbols,
    })
}

struct Writer {
    data: Vec<u8>,
    names: Vec<Sym>,
    ids: HashMap<Sym, i32>,
}

impl Writer {
    fn references<'a>(&mut self, values: impl Iterator<Item = &'a Value>, refs: &mut Vec<u8>, depth: usize) -> Option<()> {
        let mut previous: Option<(&Value, u64)> = None;
        for value in values {
            let at = match previous {
                Some((v, at)) if v.identical(value) => at,
                _ => self.item(value, depth)?,
            };
            refs.extend(at.to_le_bytes());
            previous = Some((value, at));
        }
        Some(())
    }

    fn container<'a>(&mut self, tag: u8, attr: Attr, values: impl ExactSizeIterator<Item = &'a Value>, depth: usize) -> Option<u64> {
        if attr.code() > 1 { return None; }
        self.data.resize(self.data.len().checked_next_multiple_of(16)?, 0);
        let offset = (self.data.len() - PAGE) as u64;
        if offset > MASK { return None; }
        let page = 1 + (offset >> 12);
        self.data.extend([0xfb, (page >> 32) as u8, tag, attr.code()]);
        self.data.extend((page as u32).to_le_bytes());
        self.data.extend((values.len() as u64).to_le_bytes());
        let slot = self.data.len();
        let size = values.len().checked_mul(8)?;
        self.data.resize(slot.checked_add(size)?, 0);
        let mut refs = Vec::with_capacity(size);
        self.references(values, &mut refs, depth + 1)?;
        self.data[slot..slot + size].copy_from_slice(&refs);
        Some(offset | (2 << 56))
    }

    fn name_index(&mut self, name: Sym) -> Option<i32> {
        if name.as_bytes().contains(&0) { return None; }
        if name.is_null() { return Some(i32::MIN); }
        if let Some(i) = self.ids.get(&name) { return Some(*i); }
        let i = i32::try_from(self.names.len()).ok()?;
        self.ids.insert(name, i);
        self.names.push(name);
        Some(i)
    }

    fn enumeration(&mut self, domain: &crate::Domain, indices: &[i32], attr: Attr, atom: bool) -> Option<u64> {
        if domain.name.is_null() { return None; }
        let implicit = self.names.first() == Some(&domain.name);
        let id = self.name_index(domain.name)?;
        let compact = atom || (attr == Attr::None && indices.len() <= 11);
        if !compact { self.data.resize(self.data.len().checked_next_multiple_of(16)?, 0); }
        let offset = (self.data.len() - PAGE) as u64;
        if offset > MASK { return None; }
        if compact {
            let code = if implicit { 21 } else { 20 };
            self.data.push(if atom { 127 - code } else { 127 + code });
            if !implicit { self.data.extend(id.to_le_bytes()); }
            if !atom { self.data.push(indices.len() as u8); }
        } else {
            let page = 1 + (offset >> 12);
            self.data.extend([0xfb, (page >> 32) as u8, 20, attr.code()]);
            self.data.extend((page as u32).to_le_bytes());
            self.data.extend((indices.len() as u64).to_le_bytes());
        }
        let mut bytes = Vec::with_capacity(indices.len().checked_mul(8)?);
        for &idx in indices {
            let v = if idx == i32::MIN { i64::MIN } else {
                if usize::try_from(idx).ok()? >= domain.symbols.len() { return None; }
                i64::from(idx)
            };
            bytes.extend(v.to_le_bytes());
        }
        if !compact && attr.code() >= 2 {
            index_image::write(&mut self.data, 126, &bytes, 8, Some(i64::from(id)), attr.code()).ok()?;
        } else {
            self.data.extend(bytes);
            if !compact { self.data.extend(i64::from(id).to_le_bytes()); }
        }
        Some(offset | (if compact { 1 } else { 2 } << 56))
    }

    fn item(&mut self, value: &Value, depth: usize) -> Option<u64> {
        if depth >= 256 { return None; }
        match value {
            Value::Enum(d, i) => return self.enumeration(d, &[*i], Attr::None, true),
            Value::Vector(Column::Enums(d, v)) => return self.enumeration(d, v, v.attr(), false),
            Value::List(items) | Value::Vector(Column::Mixed(items)) =>
                return self.container(77, items.attr(), items.iter(), depth),
            Value::Dict(d) => return self.container(99, d.attr(), [d.keys(), d.values()].into_iter(), depth),
            Value::Table(t) => {
                let names = crate::ops::names_of(t);
                let columns = Value::List(t.columns().iter().map(|(_, c)| Value::column(c.clone())).collect());
                return self.container(98, t.attr(), [&names, &columns].into_iter(), depth);
            }
            Value::Lambda(f) => {
                let (tag, source) = codec::lambda_parts(f);
                let namespace = Value::Symbol(Sym::new(tag));
                return self.container(100, Attr::None, [&namespace, &source].into_iter(), depth);
            }
            Value::Projection(p) => {
                let mut values = Vec::with_capacity(p.args.len() + 1);
                values.push(&p.function);
                values.extend(p.args.iter().map(|arg| arg.as_ref().unwrap_or(&Value::Hole)));
                return self.container(104, Attr::None, values.into_iter(), depth);
            }
            Value::Composition(f) => return self.container(105, Attr::None, f.iter(), depth),
            Value::Derived(op, f) => return self.container(106 + op.code(), Attr::None, std::iter::once(f.as_ref()), depth),
            Value::Unit | Value::Hole | Value::Iterator(_) | Value::Function(_) => {
                let mut wire = Vec::new();
                codec::encode(value, &mut wire).ok()?;
                if wire.len() != 2 || !(101..=103).contains(&wire[0]) { return None; }
                let offset = (self.data.len() - PAGE) as u64;
                self.data.extend([127 + wire[0], wire[1]]);
                return (offset <= MASK).then_some(offset | (1 << 56));
            }
            _ => {}
        }
        let atom;
        let (column, scalar) = match value {
            Value::Vector(c) => (c, false),
            v => {
                atom = Column::singleton(v)?;
                (&atom, true)
            }
        };
        let tag = u8::try_from(column.type_code()).ok()?;
        if !(1..=19).contains(&tag) {
            return None;
        }
        let symbols = tag == 11;
        let (bytes, compact) = if let Column::Symbols(column_names) = column {
            let compact = scalar || (column.attr() == Attr::None && column_names.len() <= 23);
            let mut bytes =
                Vec::with_capacity(
                    column_names
                        .len()
                        .checked_mul(if compact { 4 } else { 8 })?,
                );
            for name in column_names.iter().copied() {
                let index = self.name_index(name)?;
                if compact {
                    bytes.extend(index.to_le_bytes());
                } else {
                    bytes.extend(
                        (if index == i32::MIN {
                            i64::MIN
                        } else {
                            i64::from(index)
                        })
                        .to_le_bytes(),
                    );
                }
            }
            (bytes, compact)
        } else {
            let bytes = codec::payload(column)?;
            let compact = scalar || (column.attr() == Attr::None && bytes.len() <= 95);
            (bytes, compact)
        };
        if !compact {
            self.data.resize(self.data.len().checked_next_multiple_of(16)?, 0);
        }
        let offset = (self.data.len() - PAGE) as u64;
        if offset > MASK {
            return None;
        }
        let reference = if compact {
            self.data.push(if scalar { 127 - tag } else { 127 + tag });
            if !scalar {
                self.data.push(column.len() as u8);
            }
            self.data.extend(bytes);
            offset | (1 << 56)
        } else {
            let page = 1 + (offset >> 12);
            self.data.extend([
                0xfb,
                (page >> 32) as u8,
                if symbols { 20 } else { tag },
                column.attr().code(),
            ]);
            self.data.extend((page as u32).to_le_bytes());
            self.data.extend((column.len() as u64).to_le_bytes());
            if column.attr().code() < 2 {
                self.data.extend(bytes);
                if symbols {
                    self.data.extend((-1i64).to_le_bytes());
                }
            } else {
                index_image::write(
                    &mut self.data,
                    if symbols { 126 } else { tag },
                    &bytes,
                    if symbols { 8 } else { codec::width(tag)? },
                    symbols.then_some(-1),
                    column.attr().code(),
                )
                .ok()?;
            }
            if symbols { offset | (3 << 56) } else { offset }
        };
        Some(reference)
    }
}

pub(super) trait Resources {
    fn symbol(&mut self, index: i64) -> io::Result<Sym>;
    fn domain(&mut self, name: Sym) -> io::Result<std::sync::Arc<crate::Domain>>;
}

fn enum_value(resources: &mut impl Resources, id: i64, data: &[u8], n: usize, attr: Attr, atom: bool) -> io::Result<Value> {
    let name = resources.symbol(id)?;
    let domain = resources.domain(name)?;
    let bytes = data.get(..n.checked_mul(8).ok_or_else(|| invalid("invalid enum count"))?).ok_or_else(|| invalid("incomplete enum indices"))?;
    let indices = bytes.as_chunks::<8>().0.iter().map(|w| {
        let v = i64::from_le_bytes(*w);
        if v == i64::MIN { return Ok(i32::MIN); }
        i32::try_from(v).ok().filter(|&i| i >= 0 && (i as usize) < domain.symbols.len())
            .ok_or_else(|| invalid("mapped ordinal outside its domain"))
    }).collect::<io::Result<Vec<_>>>()?;
    Ok(if atom { Value::Enum(domain, indices[0]) } else { Value::Vector(Column::Enums(domain, super::Items::from(indices).with_attr(attr))) })
}

fn cell(node: &[u8], side: &Arc<dyn Region>, resources: &mut impl Resources) -> io::Result<Value> {
    let fail = || invalid("invalid mapped cell");
    let (&marker, raw) = node.split_first().ok_or_else(fail)?;
    if marker != 0xfb {
        let signed = marker.wrapping_sub(127) as i8;
        if (20..=76).contains(&signed.unsigned_abs()) {
            let (id, raw) = if signed.unsigned_abs() == 20 {
                let word = raw.get(..4).ok_or_else(fail)?;
                (i64::from(i32::from_le_bytes(word.try_into().unwrap())), &raw[4..])
            } else { (0, raw) };
            let (n, data) = if signed < 0 { (1, raw) } else {
                let (n, data) = raw.split_first().ok_or_else(fail)?;
                (usize::from(*n), data)
            };
            return enum_value(resources, id, data, n, Attr::None, signed < 0);
        }
    }
    let (tag, count, atom, attr, payload) = if marker == 0xfb {
        let header = node.get(..16).ok_or_else(fail)?;
        let count = usize::try_from(u64::from_le_bytes(header[8..].try_into().unwrap()))
            .map_err(|_| fail())?;
        (
            header[2],
            count,
            false,
            Attr::from_code(header[3]).ok_or_else(fail)?,
            &node[16..],
        )
    } else {
        let tag = marker.wrapping_sub(127) as i8;
        if tag < 0 {
            (tag.unsigned_abs(), 1, true, Attr::None, raw)
        } else {
            let (&n, payload) = raw.split_first().ok_or_else(fail)?;
            (tag as u8, usize::from(n), false, Attr::None, payload)
        }
    };
    if tag == 11 && marker != 0xfb {
        let data = payload
            .get(..count.checked_mul(4).ok_or_else(fail)?)
            .ok_or_else(fail)?;
        let symbols = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| {
                let index = i32::from_le_bytes(*w);
                if index == i32::MIN {
                    Ok(Sym::new(""))
                } else {
                    resources.symbol(i64::from(index))
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        return Ok(if atom {
            Value::Symbol(symbols[0])
        } else {
            Value::Vector(Column::Symbols(symbols.into()))
        });
    }
    if tag == 20 && marker == 0xfb {
        let end = count.checked_mul(8).ok_or_else(fail)?;
        let footer = payload
            .get(end..)
            .and_then(|b| b.get(..8))
            .ok_or_else(fail)?;
        let id = i64::from_le_bytes(footer.try_into().unwrap());
        if id >= 0 { return enum_value(resources, id, payload, count, attr, false); }
        if id != -1 { return Err(invalid("invalid symbol footer")); }
        let symbols = payload[..end]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|w| {
                let index = i64::from_le_bytes(*w);
                if index == i64::MIN {
                    Ok(Sym::new(""))
                } else {
                    resources.symbol(index)
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        return Ok(Value::Vector(
            Column::Symbols(symbols.into()).with_attr(attr),
        ));
    }
    if !(1..=19).contains(&tag) || tag == 11 {
        return Err(invalid("unsupported mapped cell type"));
    }
    let size = codec::width(tag)
        .and_then(|w| w.checked_mul(count))
        .ok_or_else(fail)?;
    let bytes = payload.get(..size).ok_or_else(fail)?;
    let col = if size >= PAGE {
        /*
         * The payload is a suffix of the companion image. Keep the region
         * alive for large rows. Copy tiny cells to avoid pinning an entire file.
         */
        let offset = side.bytes().len() - payload.len();
        super::mapped_column(tag, Arc::clone(side), offset, count)?
    } else {
        codec::column_from(tag, bytes, true).ok_or_else(fail)?
    };
    Ok(if atom {
        col.item(0)
    } else {
        Value::Vector(col.with_attr(attr))
    })
}

/// References are relative to the companion data page. Memoize shared immutable
/// children, and reject a back edge before descending into an active reference.
fn read_reference(
    reference: u64,
    side: &Arc<dyn Region>,
    resources: &mut impl Resources,
    active: &mut Vec<usize>,
    cache: &mut HashMap<usize, Value>,
) -> io::Result<Value> {
    let bad = || invalid("invalid mapped container");
    let offset = usize::try_from(reference & MASK).map_err(|_| bad())?;
    if let Some(value) = cache.get(&offset) { return Ok(value.clone()); }
    if active.len() >= 256 || active.contains(&offset) { return Err(invalid("invalid mapped nesting")); }
    let node = side.bytes().get(PAGE..).and_then(|data| data.get(offset..)).ok_or_else(bad)?;
    let value = match node {
        [0xfb, _, tag @ (0 | 77..=100 | 104..=111), attr, ..] => {
            let attr = Attr::from_code(*attr).ok_or_else(bad)?;
            let n = usize::try_from(u64::from_le_bytes(node.get(8..16).ok_or_else(bad)?.try_into().unwrap())).map_err(|_| bad())?;
            match tag {
                98..=100 if n != 2 => return Err(bad()),
                104 | 105 if n == 0 => return Err(bad()),
                106..=111 if n != 1 => return Err(bad()),
                _ => {}
            }
            let refs = node[16..].get(..n.checked_mul(8).ok_or_else(bad)?).ok_or_else(bad)?;
            active.push(offset);
            let mut children = refs.as_chunks::<8>().0.iter().map(|word|
                read_reference(u64::from_le_bytes(*word), side, resources, active, cache)
            ).collect::<io::Result<Vec<_>>>()?;
            active.pop();
            match tag {
                99 => {
                    let values = children.pop().ok_or_else(bad)?;
                    let dict = crate::Dict::new(children.pop().ok_or_else(bad)?, values).map_err(|_| bad())?;
                    Value::Dict(std::sync::Arc::new(dict.with_attr(attr)))
                }
                98 => {
                    let columns = children.pop().ok_or_else(bad)?;
                    let Value::Vector(Column::Symbols(names)) = children.pop().ok_or_else(bad)? else { return Err(bad()); };
                    let Value::List(columns) = columns else { return Err(bad()); };
                    if columns.len() != names.len() { return Err(bad()); }
                    let mut fields = Vec::with_capacity(names.len());
                    for (name, value) in names.iter().zip(columns.iter()) {
                        let column = match value {
                            Value::Vector(col) => col.clone(),
                            Value::List(v) => Column::Mixed(v.clone()),
                            Value::Table(t) => Column::NestedTable(t.clone()),
                            _ => return Err(bad()),
                        };
                        fields.push((name.name_key().into_owned(), column));
                    }
                    Value::Table(std::sync::Arc::new(crate::Table::with_any_names(fields).map_err(|_| bad())?.with_attr(attr)))
                }
                100 => {
                    let Some(Value::Vector(Column::Chars(text))) = children.pop() else { return Err(bad()); };
                    let Some(Value::Symbol(namespace)) = children.pop() else { return Err(bad()); };
                    codec::from_lambda_parts(std::str::from_utf8(namespace.as_bytes()).map_err(|_| bad())?, &text).map_err(|_| bad())?
                }
                104 => {
                    let mut children = children.into_iter();
                    let function = children.next().ok_or_else(bad)?;
                    let args = children.map(|v| (!matches!(v, Value::Hole)).then_some(v)).collect();
                    Value::Projection(std::sync::Arc::new(crate::value::Projection { function, args }))
                }
                105 => Value::Composition(std::sync::Arc::new(children)),
                106..=111 => Value::Derived(crate::value::Adverb::from_code(tag - 106).ok_or_else(bad)?,
                    std::sync::Arc::new(children.pop().ok_or_else(bad)?)),
                _ => Value::List(super::Items::from(children).with_attr(attr)),
            }
        }
        [127, 0, ..] => Value::List(super::Items::default()),
        [228..=230, op, ..] => {
            let wire = [node[0] - 127, *op];
            codec::decode(&wire, true).map_err(|_| bad())?.0
        }
        _ => cell(node, side, resources)?,
    };
    cache.insert(offset, value.clone());
    Ok(value)
}

pub(super) fn decode(
    main: &[u8],
    side: &Arc<dyn Region>,
    resources: &mut impl Resources,
) -> io::Result<Value> {
    if !root(main)
        || !matches!(main[4081], 0 | 1)
        || !side.bytes().starts_with(&[0xfd, 0x20])
        || side.bytes().get(4082) != Some(&4)
    {
        return Err(invalid("unsupported mapped column image"));
    }
    if side.bytes().len() < PAGE { return Err(invalid("incomplete mapped companion")); }
    let attr = Attr::from_code(main[4083])
        .filter(|a| a.code() <= 1)
        .ok_or_else(|| invalid("invalid mapped root attribute"))?;
    let (roots, rest) = main
        .get(PAGE..)
        .ok_or_else(|| invalid("incomplete mapped header"))?
        .as_chunks::<8>();
    if !rest.is_empty() {
        return Err(invalid("partial mapped root reference"));
    }
    let mut cache = HashMap::<usize, Value>::new();
    let mut active = Vec::new();
    let values = roots.iter().map(|r| read_reference(u64::from_le_bytes(*r), side, resources, &mut active, &mut cache))
        .collect::<io::Result<Vec<_>>>()?;
    let values = super::Items::from(values);
    Ok(Value::List(if crate::table::list_has(&values, attr) {
        values.with_attr(attr)
    } else {
        values
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Symbols;
    impl Resources for Symbols {
        fn symbol(&mut self, _: i64) -> io::Result<Sym> { Ok(Sym::new("v")) }
        fn domain(&mut self, _: Sym) -> io::Result<std::sync::Arc<crate::Domain>> { Err(invalid("no enum in fixture")) }
    }
    #[test]
    fn read_shared_children_through_mixed_lists_dictionaries_and_tables() {
        let mut main = header(77, 0);
        let mut side = header(4, 0);
        fn container(side: &mut Vec<u8>, tag: u8, refs: &[u64]) {
            side.extend([0xfb, 0, tag, 0, 1, 0, 0, 0]);
            side.extend((refs.len() as u64).to_le_bytes());
            for r in refs { side.extend(r.to_le_bytes()); }
        }
        container(&mut side, 77, &[48, 80, 48]);
        side.resize(PAGE + 48, 0);
        container(&mut side, 98, &[112, 128]);
        container(&mut side, 99, &[112, 152]);
        side.extend([138, 1, 0, 0, 0, 0]); // compact symbol vector
        side.resize(PAGE + 128, 0);
        container(&mut side, 77, &[152]);
        side.extend([134, 1]); // compact long vector
        side.extend(42i64.to_le_bytes());
        main.extend(0u64.to_le_bytes());
        let Value::List(root) = decode(&main, &(Arc::new(side.clone()) as Arc<dyn Region>), &mut Symbols).unwrap() else { panic!() };
        let Value::List(rows) = &root[0] else { panic!() };
        assert_eq!(rows[0], rows[2]);
        let Value::Table(t) = &rows[0] else { panic!() };
        assert_eq!(t.column("v").unwrap().item(0), Value::Long(42));
        let Value::Dict(d) = &rows[1] else { panic!() };
        assert_eq!(d.values(), &Value::Vector(Column::Longs(vec![42].into())));
        side[PAGE + 16..PAGE + 24].fill(0);
        assert!(decode(&main, &(Arc::new(side) as Arc<dyn Region>), &mut Symbols).is_err());
    }
}
