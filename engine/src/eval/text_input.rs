//! Typed delimited, fixed-width and key/value text input.
use super::Database;
use crate::{Column, QError, Sym, Value, ops};
use std::collections::HashSet;

fn delimiter_at(bytes: &[u8], delimiter: u8, quotes: bool) -> usize {
    let mut i = 0;
    if quotes && bytes.first() == Some(&b'"') {
        i = 1;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                i += 1;
                if bytes.get(i) != Some(&b'"') {
                    break;
                }
            }
            i += 1;
        }
    }
    i + bytes[i..]
        .iter()
        .position(|&b| b == delimiter)
        .unwrap_or(bytes.len() - i)
}

fn unquote(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_prefix(b"\"")
        .map_or(bytes, |inner| inner.strip_suffix(b"\"").unwrap_or(inner))
}

fn string(bytes: &[u8], quotes: bool) -> Value {
    let mut out = Vec::with_capacity(bytes.len());
    if quotes && bytes.starts_with(b"\"") {
        let mut iter = unquote(bytes).iter().copied().peekable();
        while let Some(b) = iter.next() {
            out.push(b);
            if b == b'"' {
                iter.next_if_eq(&b'"');
            }
        }
    } else {
        out.extend_from_slice(bytes);
    }
    Value::Vector(Column::Chars(out.into()))
}

fn key_values(spec: &[u8], source: &Value) -> Result<Value, QError> {
    let Value::Vector(Column::Chars(bytes)) = source else {
        return Err(ops::type_err());
    };
    let (kind, between, separator, quoted) = match *spec {
        [kind, between, sep] => (kind, between, sep, false),
        [kind, between, b'*', sep] => (kind, between, sep, true),
        [_, _, _, _] => return Err(QError::from_text("[IJS].. missing *")),
        _ => return Err(ops::type_err()),
    };
    let tag = match kind {
        b'S' => 11,
        b'I' => 6,
        b'J' | 0 => 7,
        _ => return Err(QError::from_text("[IJS]..")),
    };
    let mut keys = ops::cast::empty_column_for(tag).ok_or_else(ops::type_err)?;
    let mut values = Vec::new();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let key_end = delimiter_at(rest, between, quoted);
        let sep = delimiter_at(rest, separator, quoted);
        let key_end = key_end.min(sep);
        let key = &rest[..key_end];
        let (value, consumed) = if rest.get(key_end) == Some(&between) {
            let tail = &rest[key_end + 1..];
            let end = delimiter_at(tail, separator, quoted);
            (&tail[..end], key_end + 1 + end)
        } else {
            (&[][..], key_end)
        };
        keys.push(&ops::cast::parse_text_field(
            tag,
            if quoted { unquote(key) } else { key },
        ))
        .ok_or_else(ops::type_err)?;
        values.push(string(value, quoted));
        rest = rest.get(consumed + 1..).unwrap_or_default();
    }
    Ok(Value::List(
        vec![Value::column(keys), Value::List(values.into())].into(),
    ))
}

struct Field {
    tag: i16,
    column: Column,
    name: String,
}
struct Reader {
    fields: Vec<Option<Field>>,
    delimiter: u8,
    widths: Option<Vec<usize>>,
    stride: usize,
    header: bool,
    table: bool,
}
impl Reader {
    fn new(letters: &[u8], layout: &Value) -> Result<Self, QError> {
        let (delimiter, widths, header) = match layout {
            Value::Char(c) => (*c, None, false),
            Value::Vector(Column::Chars(v)) if v.len() == 1 => (v[0], None, true),
            Value::Vector(Column::Longs(w)) => {
                if w.len() != letters.len() {
                    return Err(ops::length());
                }
                let widths = w
                    .iter()
                    .map(|&n| usize::try_from(n).map_err(|_| ops::length()))
                    .collect::<Result<Vec<_>, _>>()?;
                (0, Some(widths), false)
            }
            _ => return Err(ops::type_err()),
        };
        let stride = widths
            .as_ref()
            .map(|w| {
                w.iter().try_fold(0usize, |total, n| {
                    total.checked_add(*n).ok_or_else(ops::limit)
                })
            })
            .transpose()?
            .unwrap_or(0);
        if widths.is_some() && stride == 0 {
            return Err(ops::length());
        }
        let fields = letters
            .iter()
            .map(|&c| {
                if c == b' ' {
                    return Ok(None);
                }
                let (tag, column) = if c == b'*' {
                    (0, Column::Mixed(Vec::new().into()))
                } else {
                    let t = ops::cast::letter_type(c).ok_or_else(ops::type_err)?;
                    (t, ops::cast::empty_column_for(t).ok_or_else(ops::type_err)?)
                };
                Ok(Some(Field {
                    tag,
                    column,
                    name: String::new(),
                }))
            })
            .collect::<Result<_, QError>>()?;
        Ok(Self {
            fields,
            delimiter,
            widths,
            stride,
            header,
            table: header,
        })
    }

    fn row(&mut self, mut bytes: &[u8]) -> Result<(), QError> {
        bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        if self.widths.is_some() && bytes.len() != self.stride {
            return Err(ops::length());
        }
        let mut names = HashSet::new();
        for (i, field) in self.fields.iter_mut().enumerate() {
            let n = self
                .widths
                .as_ref()
                .map_or_else(|| delimiter_at(bytes, self.delimiter, true), |w| w[i]);
            let raw = &bytes[..n];
            bytes = &bytes[(n + usize::from(self.widths.is_none() && n < bytes.len()))..];
            let Some(field) = field else {
                continue;
            };
            if self.header {
                let base = unquote(raw);
                let base = if base.is_empty() { &b"x"[..] } else { base };
                let mut candidate = base.to_vec();
                let mut suffix = 0;
                while !names.insert(candidate.clone()) {
                    suffix += 1;
                    candidate.truncate(base.len());
                    candidate.extend_from_slice(suffix.to_string().as_bytes());
                }
                field.name = Sym::from_bytes(&candidate).name_key().into_owned();
            } else {
                let item = if field.tag == 0 {
                    string(raw, true)
                } else {
                    ops::cast::parse_text_field(field.tag, unquote(raw))
                };
                field.column.push(&item).ok_or_else(ops::type_err)?;
            }
        }
        self.header = false;
        Ok(())
    }

    fn finish(mut self, scalar: bool) -> Result<Value, QError> {
        if self.header {
            self.row(&[])?;
        }
        let fields = self.fields.into_iter().flatten();
        if self.table {
            ops::table(fields.map(|f| (f.name, Value::column(f.column))).collect())
        } else if scalar {
            Ok(Value::from_items(
                fields.map(|f| f.column.item(0)).collect(),
            ))
        } else {
            Ok(Value::List(
                fields.map(|f| Value::column(f.column)).collect(),
            ))
        }
    }
}

struct Lines {
    pending: Vec<u8>,
    multiline: bool,
    quoted: bool,
}
impl Lines {
    fn feed(&mut self, bytes: &[u8], reader: &mut Reader) -> Result<(), QError> {
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if self.multiline && b == b'"' {
                self.quoted = !self.quoted;
            }
            if b == b'\n' && !self.quoted {
                if self.pending.is_empty() {
                    reader.row(&bytes[start..i])?;
                } else {
                    self.pending.extend_from_slice(&bytes[start..i]);
                    reader.row(&self.pending)?;
                    self.pending.clear();
                }
                start = i + 1;
            }
        }
        self.pending.extend_from_slice(&bytes[start..]);
        Ok(())
    }
}

impl Database {
    pub(super) fn read_text_records(
        &mut self,
        spec: &Value,
        source: &Value,
    ) -> Result<Value, QError> {
        if let Value::Vector(Column::Chars(options)) = spec {
            return key_values(options, source);
        }
        let Value::List(options) = spec else {
            return Err(ops::type_err());
        };
        let (letters, layout, multiline) = match &options[..] {
            [Value::Vector(Column::Chars(s)), layout] => (s, layout, false),
            [Value::Vector(Column::Chars(s)), layout, Value::Long(flag)] => (s, layout, *flag != 0),
            _ => return Err(ops::type_err()),
        };
        let mut reader = Reader::new(letters, layout)?;
        if let (Value::Char(_), Value::Vector(Column::Chars(bytes))) = (layout, source) {
            reader.row(bytes)?;
            return reader.finish(true);
        }
        let mut lines = Lines {
            pending: Vec::new(),
            multiline,
            quoted: false,
        };
        match source {
            Value::List(items) if !matches!(items.first(), Some(Value::Symbol(s)) if s.starts_with_byte(b':')) => {
                for item in items {
                    let Value::Vector(Column::Chars(bytes)) = item else {
                        return Err(ops::type_err());
                    };
                    lines.feed(bytes, &mut reader)?;
                    lines.feed(b"\n", &mut reader)?;
                }
            }
            Value::Symbol(_) | Value::List(_) => {
                self.visit_file_bytes(source, |chunk| lines.feed(chunk, &mut reader))?
            }
            Value::Vector(Column::Chars(bytes) | Column::Bytes(bytes)) => {
                if reader.widths.is_some() && bytes.len() < reader.stride {
                    return Err(ops::type_err());
                }
                lines.feed(bytes, &mut reader)?;
            }
            _ => return Err(ops::type_err()),
        }
        if !lines.pending.is_empty() {
            reader.row(&lines.pending)?;
        }
        reader.finish(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiline_fields_and_crlf_survive_one_byte_reads() {
        let layout = Value::Vector(Column::Chars(vec![b','].into()));
        let mut reader = Reader::new(b"SS", &layout).unwrap();
        let mut lines = Lines {
            pending: vec![],
            multiline: true,
            quoted: false,
        };
        for b in b"a,b\r\n\"x,\ny\",z\r\n" {
            lines.feed(&[*b], &mut reader).unwrap();
        }
        let Value::Table(t) = reader.finish(false).unwrap() else {
            panic!("table expected");
        };
        assert_eq!(
            t.column("a").unwrap().item(0),
            Value::Symbol(Sym::from_bytes(b"x,\ny"))
        );
        assert_eq!(t.column("b").unwrap().item(0), Value::Symbol(Sym::new("z")));
    }
}
