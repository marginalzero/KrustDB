//! Schema-directed fixed-record input for dyadic 1:.
use super::Database;
use crate::{codec, ops, Column, QError, Value};
use std::ops::Range;

struct Field {
    range: Range<usize>,
    raw: bool,
    tag: i16,
    column: Column,
}

struct Reader {
    fields: Vec<Field>,
    stride: usize,
    little: bool,
    pending: Vec<u8>,
}

impl Reader {
    fn new(spec: &Value) -> Result<Self, QError> {
        let Value::List(pair) = spec else { return Err(ops::type_err()); };
        let (letters, widths, little) = match &pair[..] {
            [Value::Vector(Column::Chars(t)), Value::Vector(Column::Longs(w))] => (t, w, true),
            [Value::Vector(Column::Longs(w)), Value::Vector(Column::Chars(t))] => (t, w, false),
            _ => return Err(ops::type_err()),
        };
        if widths.len() != letters.len() { return Err(ops::length()); }
        let mut stride = 0usize;
        let mut fields = Vec::new();
        for (&letter, &width) in letters.iter().zip(widths.iter()) {
            let width = usize::try_from(width).map_err(|_| ops::length())?;
            let start = stride;
            stride = stride.checked_add(width).ok_or_else(ops::limit)?;
            if letter == b' ' { continue; }
            let (tag, column) = if letter == b'*' {
                (0, Column::Mixed(Vec::new().into()))
            } else {
                let tag = ops::cast::letter_type(letter).ok_or_else(ops::type_err)?;
                (tag, ops::cast::empty_column_for(tag).ok_or_else(ops::type_err)?)
            };
            let raw = letter.is_ascii_lowercase() && tag != 11;
            if raw && codec::width(tag as u8) != Some(width) { return Err(ops::length()); }
            fields.push(Field { range: start..stride, raw, tag, column });
        }
        if stride == 0 { return Err(ops::length()); }
        Ok(Self { fields, stride, little, pending: Vec::new() })
    }

    fn records(&mut self, data: &[u8]) -> Result<(), QError> {
        for field in &mut self.fields {
            if field.raw {
                let decoded = codec::fixed::record_column(
                    field.tag as u8,
                    data,
                    self.stride,
                    field.range.clone(),
                    self.little,
                )
                .ok_or_else(ops::length)?;
                if field.column.is_empty() {
                    field.column = decoded;
                } else {
                    field.column.extend(decoded).map_err(|_| ops::type_err())?;
                }
            } else {
                for row in data.chunks_exact(self.stride) {
                    let bytes = &row[field.range.clone()];
                    let value = if field.tag == 0 { Value::Vector(Column::Chars(bytes.to_vec().into())) }
                        else { ops::cast::parse_text_field(field.tag, bytes) };
                    field.column.push(&value).ok_or_else(ops::type_err)?;
                }
            }
        }
        Ok(())
    }

    fn feed(&mut self, mut bytes: &[u8]) -> Result<(), QError> {
        if !self.pending.is_empty() {
            let count = bytes.len().min(self.stride - self.pending.len());
            self.pending.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.pending.len() < self.stride { return Ok(()); }
            let mut record = std::mem::take(&mut self.pending);
            self.records(&record)?;
            record.clear();
            self.pending = record;
        }
        let complete = bytes.len() - bytes.len() % self.stride;
        if complete > 0 { self.records(&bytes[..complete])?; }
        self.pending.extend_from_slice(&bytes[complete..]);
        Ok(())
    }
}

impl Database {
    /// Process complete fixed-width records using one pinned source generation.
    /// Accumulate the transformed output privately, then publish the whole import.
    pub(super) fn import_partition_records(&mut self, session: &mut super::Session, args: &[Value]) -> Result<Value, QError> {
        use super::files::{file_path, os_error_path};
        use crate::{Table, encoded, fs};
        use std::{io, sync::Arc};
        self.check_binding_write()?;
        self.check_file_access()?;
        let [Value::List(dest), Value::List(source), Value::Vector(Column::Symbols(fields)), spec, transform] = args else {
            return Err(ops::type_err());
        };
        let [root, part, Value::Symbol(name)] = &dest[..] else { return Err(ops::type_err()); };
        let root = file_path(root)?;
        let root = self.host.files().canonical_planned(&root).map_err(|e| os_error_path(&root, &e))?;
        let target = self.partition_target(&root, part, *name)?;
        let [file, offset, length] = &source[..] else { return Err(ops::type_err()); };
        let path = file_path(file)?;
        let offset = ops::as_long(offset).and_then(|n| u64::try_from(n).ok()).ok_or_else(ops::type_err)?;
        let length = ops::as_long(length).ok_or_else(ops::type_err)?;
        let batch = ops::as_long(&self.lookup_global(session, ".Q.M")?).filter(|n| *n > 0)
            .ok_or_else(ops::domain)?.min(1_000_000) as u64;
        let schema = Reader::new(spec)?;
        if fields.len() != schema.fields.len() { return Err(ops::length()); }
        let stride = schema.stride as u64;
        let batch_bytes = stride.saturating_mul(batch);
        let names: Vec<_> = fields.iter().map(|name| name.name_key().into_owned()).collect();
        let fd = self.host.files().open(&path, fs::OpenMode::Read).map_err(|e| os_error_path(&path, &e))?;
        let result = (|| {
            let physical = fs::descriptor_len(self.host.files(), fd).map_err(|e| os_error_path(&path, &e))?;
            let mut stats = encoded::ReadStats::default();
            let contents = encoded::LogicalContents::open(self.host.files(), fd, physical, self.master_key.as_ref(), &mut stats)
                .map_err(|e| os_error_path(&path, &e))?;
            let end = if length <= 0 { contents.len.saturating_sub(length.unsigned_abs()) }
                else { offset.saturating_add(length as u64).min(contents.len) };
            let mut cursor = offset.min(end);
            if !(end - cursor).is_multiple_of(stride) { return Err(ops::length()); }
            let mut accumulated: Option<Table> = None;
            while cursor < end {
                let bytes = (end - cursor).min(batch_bytes);
                let mut reader = Reader::new(spec)?;
                contents.visit(encoded::cache(), self.host.files(), fd, &path, cursor, Some(bytes),
                    &mut |chunk| reader.feed(chunk).map_err(io::Error::other), &mut stats)
                    .map_err(|e| e.get_ref().and_then(|e| e.downcast_ref::<QError>()).cloned().unwrap_or_else(|| os_error_path(&path, &e)))?;
                if !reader.pending.is_empty() { return Err(ops::length()); }
                let columns = names.iter().cloned().zip(reader.fields.into_iter().map(|f| f.column)).collect();
                let input = Value::Table(Arc::new(Table::new(columns).map_err(super::table_error)?));
                let Value::Table(output) = self.apply_value(session, transform, vec![input])? else { return Err(ops::type_err()); };
                let output = Arc::unwrap_or_clone(output);
                if let Some(t) = &mut accumulated { t.append(output).map_err(super::table_error)?; }
                else { accumulated = Some(output); }
                cursor += bytes;
            }
            Ok(accumulated)
        })();
        let closed = self.host.files().close(fd).map_err(|e| os_error_path(&path, &e));
        let table = result?;
        closed?;
        if let Some(table) = table { self.publish_import(session, &root, &target, table)?; }
        Ok(Value::Unit)
    }

    pub(super) fn read_binary_records(&mut self, spec: &Value, source: &Value) -> Result<Value, QError> {
        let mut reader = Reader::new(spec)?;
        match source {
            Value::Vector(Column::Bytes(b) | Column::Chars(b)) => {
                for chunk in b.chunks(65536) { reader.feed(chunk)?; }
            }
            Value::List(_) | Value::Symbol(_) => self.visit_file_bytes(source, |chunk| reader.feed(chunk))?,
            _ => return Err(ops::type_err()),
        }
        if !reader.pending.is_empty() { return Err(ops::length()); }
        Ok(Value::List(reader.fields.into_iter().map(|f| Value::column(f.column)).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_fields_match_packed_columns_across_chunk_boundaries() {
        let mut rng = fastrand::Rng::with_seed(710);
        for byte in b"bgxhijefcpmdznuvt" {
            let tag = ops::cast::letter_type(*byte).unwrap() as u8;
            let width = codec::width(tag).unwrap();
            let stride = width + 5;
            let mut data = vec![0; stride * 257];
            rng.fill(&mut data);
            if tag == 1 {
                for row in data.chunks_exact_mut(stride) {
                    row[3] &= 1;
                }
            }
            let packed = data
                .chunks_exact(stride)
                .flat_map(|r| &r[3..3 + width])
                .copied()
                .collect::<Vec<_>>();
            for little in [true, false] {
                let expected = codec::column_from(tag, &packed, little).unwrap();
                let mut spec = vec![
                    Value::Vector(Column::Chars(vec![b' ', *byte, b'c', b' '].into())),
                    Value::Vector(Column::Longs(vec![3, width as i64, 1, 1].into())),
                ];
                if !little {
                    spec.reverse();
                }
                let spec = Value::List(spec.into());
                for chunk in [1, stride - 1, stride, 128, data.len()] {
                    let mut reader = Reader::new(&spec).unwrap();
                    for part in data.chunks(chunk) {
                        reader.feed(part).unwrap();
                    }
                    assert!(reader.pending.is_empty());
                    assert_eq!(reader.fields[0].column, expected, "{tag} {little} {chunk}");
                    let chars = data
                        .chunks_exact(stride)
                        .map(|row| row[3 + width])
                        .collect();
                    assert_eq!(reader.fields[1].column, Column::Chars(chars));
                }
            }
        }
    }

    #[test]
    fn malformed_boolean_in_a_split_record_is_a_length_error() {
        let spec = Value::List(
            vec![
                Value::Vector(Column::Chars(b"cb".to_vec().into())),
                Value::Vector(Column::Longs(vec![1, 1].into())),
            ]
            .into(),
        );
        for bad in [2, 128, 255] {
            let mut reader = Reader::new(&spec).unwrap();
            reader.feed(&[255, 0, 0, 1, 7]).unwrap();
            assert_eq!(
                reader.feed(&[bad]).unwrap_err().kind(),
                crate::ErrorKind::Length
            );
        }
    }

    #[test]
    fn unaligned_big_endian_records_split_at_every_byte() {
        let spec = Value::List(vec![
            Value::Vector(Column::Longs(vec![1, 4].into())),
            Value::Vector(Column::Chars(b"ci".to_vec().into())),
        ].into());
        let mut reader = Reader::new(&spec).unwrap();
        for b in [65, 0, 0, 0, 1, 66, 255, 255, 255, 254] { reader.feed(&[b]).unwrap(); }
        assert!(reader.pending.is_empty());
        assert_eq!(reader.fields[0].column, Column::Chars(b"AB".to_vec().into()));
        assert_eq!(reader.fields[1].column, Column::Ints(vec![1, -2].into()));
    }
}
