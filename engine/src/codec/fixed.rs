//! Fixed-width columns whose payloads admit every bit pattern. Boolean
//! validation, enum domains and variable-width data stay with their decoders.
use super::{Column, Items, width};
use crate::items::Plain;
use std::convert::Infallible;

/// The source supplies complete items in little-endian order. GUIDs are
/// opaque bytes. Only this dispatch chooses the type and conversion.
pub(crate) trait FixedColumnSource: Sized {
    type Error;

    /// Decode numeric items with `T::from_le_bytes` or copy their native
    /// representation directly when the byte orders agree.
    fn items<T: Plain, const N: usize>(
        self,
        from: impl Fn([u8; N]) -> T,
    ) -> Result<Items<T>, Self::Error>;

    fn guids(self) -> Result<Items<[u8; 16]>, Self::Error> {
        self.items(|item| item)
    }

    fn bytes(self) -> Result<Items<u8>, Self::Error> {
        self.items(u8::from_le_bytes)
    }

    fn column(self, tag: u8) -> Result<Option<Column>, Self::Error> {
        Ok(Some(match tag {
            2 => Column::Guids(self.guids()?),
            4 => Column::Bytes(self.bytes()?),
            5 => Column::Shorts(self.items(i16::from_le_bytes)?),
            6 => Column::Ints(self.items(i32::from_le_bytes)?),
            7 => Column::Longs(self.items(i64::from_le_bytes)?),
            8 => Column::Reals(self.items(f32::from_le_bytes)?),
            9 => Column::Floats(self.items(f64::from_le_bytes)?),
            10 => Column::Chars(self.bytes()?),
            12 => Column::Timestamps(self.items(i64::from_le_bytes)?),
            13 => Column::Months(self.items(i32::from_le_bytes)?),
            14 => Column::Dates(self.items(i32::from_le_bytes)?),
            15 => Column::Datetimes(self.items(f64::from_le_bytes)?),
            16 => Column::Timespans(self.items(i64::from_le_bytes)?),
            17 => Column::Minutes(self.items(i32::from_le_bytes)?),
            18 => Column::Seconds(self.items(i32::from_le_bytes)?),
            19 => Column::Times(self.items(i32::from_le_bytes)?),
            _ => return Ok(None),
        }))
    }
}

struct Payload<'a> {
    bytes: &'a [u8],
    little: bool,
}

fn numeric_items<T, const N: usize>(
    bytes: impl Iterator<Item = [u8; N]>,
    little: bool,
    from: impl Fn([u8; N]) -> T,
) -> Items<T> {
    bytes
        .map(|mut item| {
            if !little {
                item.reverse();
            }
            from(item)
        })
        .collect()
}

impl FixedColumnSource for Payload<'_> {
    type Error = Infallible;

    fn guids(self) -> Result<Items<[u8; 16]>, Self::Error> {
        Ok(self.bytes.as_chunks::<16>().0.to_vec().into())
    }

    fn bytes(self) -> Result<Items<u8>, Self::Error> {
        Ok(self.bytes.to_vec().into())
    }

    fn items<T: Plain, const N: usize>(
        self,
        from: impl Fn([u8; N]) -> T,
    ) -> Result<Items<T>, Self::Error> {
        if self.little == cfg!(target_endian = "little") {
            return Ok(Items::copy_native(self.bytes));
        }
        let (items, tail) = self.bytes.as_chunks::<N>();
        debug_assert!(tail.is_empty());
        Ok(numeric_items(items.iter().copied(), self.little, from))
    }
}

/// A field in complete fixed-width records. The record layout is checked
/// before dispatch, so each row contains one full item at the same offset.
struct Field<'a> {
    rows: std::slice::ChunksExact<'a, u8>,
    offset: usize,
    little: bool,
}

impl Field<'_> {
    fn values<const N: usize>(&self) -> impl Iterator<Item = [u8; N]> {
        self.rows.clone().map(|row| {
            row[self.offset..][..N]
                .try_into()
                .expect("checked field width")
        })
    }
}

impl FixedColumnSource for Field<'_> {
    type Error = Infallible;

    fn guids(self) -> Result<Items<[u8; 16]>, Self::Error> {
        Ok(self.values().collect())
    }

    fn items<T: Plain, const N: usize>(
        self,
        from: impl Fn([u8; N]) -> T,
    ) -> Result<Items<T>, Self::Error> {
        Ok(numeric_items(self.values(), self.little, from))
    }
}

/// Decode one raw field without packing the bytes into an intermediate buffer.
pub(crate) fn record_column(
    tag: u8,
    data: &[u8],
    stride: usize,
    range: std::ops::Range<usize>,
    little: bool,
) -> Option<Column> {
    if stride == 0
        || !data.len().is_multiple_of(stride)
        || range.end > stride
        || range.len() != width(tag)?
    {
        return None;
    }
    if range.len() == stride {
        return column_from(tag, data, little);
    }
    let field = Field {
        rows: data.chunks_exact(stride),
        offset: range.start,
        little,
    };
    if tag == 1 {
        if field.values::<1>().any(|[b]| b > 1) {
            return None;
        }
        return Some(Column::Bools(
            field.values::<1>().map(|[b]| b == 1).collect(),
        ));
    }
    let Ok(column) = field.column(tag);
    column
}

pub(super) fn vector_width(tag: u8) -> Option<usize> {
    // Enum ordinals have a storage width but cannot travel without a domain.
    width(tag).filter(|_| tag < 20)
}

fn checked_count(tag: u8, bytes: &[u8]) -> Option<usize> {
    let size = vector_width(tag)?;
    if !bytes.len().is_multiple_of(size) {
        return None;
    }
    if tag == 1 {
        // Only the low bit of each byte is valid. Check before allocating.
        let (words, tail) = bytes.as_chunks::<8>();
        const INVALID: u64 = u64::from_ne_bytes([!1; 8]);
        if words.iter().any(|&w| u64::from_ne_bytes(w) & INVALID != 0)
            || tail.iter().any(|&b| b > 1)
        {
            return None;
        }
    }
    Some(bytes.len() / size)
}

fn prefix_for(tag: u8, count: usize, kind: u8, capability: u8) -> Result<Vec<u8>, &'static str> {
    super::check_type(i16::from(tag), capability)?;
    let size = vector_width(tag).ok_or("type")?;
    let mut prefix = Vec::with_capacity(18);
    prefix.extend([1, kind, 0, 0, 0, 0, 0, 0]);
    super::list_header(
        tag,
        super::Attr::None,
        count as u64,
        capability,
        &mut prefix,
    )?;
    let length = count
        .checked_mul(size)
        .and_then(|bytes| bytes.checked_add(prefix.len()))
        .filter(|&n| n <= super::frame_limit(usize::MAX, capability))
        .ok_or("limit")?;
    super::write_length(&mut prefix, length as u64)?;
    Ok(prefix)
}

/// Complete IPC and list headers for uncompressed little-endian items
/// with no attribute. Append the original slice to finish the frame.
pub fn vector_prefix(
    tag: u8,
    bytes: &[u8],
    kind: u8,
    capability: u8,
) -> Result<Vec<u8>, &'static str> {
    let count = checked_count(tag, bytes).ok_or("type")?;
    prefix_for(tag, count, kind, capability)
}

/// Borrow the type and items when the entire message body is a single
/// fixed-width vector. The bytes retain the original wire order. The
/// attribute is validated but omitted from the result.
pub fn vector_payload(bytes: &[u8], little: bool) -> Option<(u8, &[u8])> {
    let mut cursor = super::Cursor {
        charge: None,
        normalize_atoms: false,
        bytes,
        pos: 0,
        little,
    };
    let tag = cursor.byte().ok()?;
    let (_, data) = cursor.fixed_bytes(tag).ok()?;
    if cursor.pos != bytes.len() {
        return None;
    }
    checked_count(tag, data)?;
    Some((tag, data))
}

/// A fixed-width column of type `tag` from its items. GUIDs are bytes in
/// either byte order.
pub fn column_from(tag: u8, bytes: &[u8], little: bool) -> Option<Column> {
    checked_count(tag, bytes)?;
    if tag == 1 {
        return Some(Column::Bools(bytes.iter().map(|&b| b == 1).collect()));
    }
    let payload = Payload { bytes, little };
    let Ok(column) = payload.column(tag);
    column
}

#[test]
fn vector_prefix_matches_encoding_and_rejects_bad_items() {
    let bytes = [0u8; 32];
    for tag in 0..=20 {
        for capability in 0..=7 {
            let actual = vector_prefix(tag, &bytes, 2, capability).map(|mut header| {
                header.extend(bytes);
                header
            });
            let expected = column_from(tag, &bytes, true)
                .ok_or("type")
                .and_then(|column| {
                    super::encode_frame(&crate::Value::Vector(column), 2, capability)
                });
            assert_eq!(actual, expected, "tag {tag}, capability {capability}");
        }
    }
    assert_eq!(vector_prefix(7, &bytes[..31], 0, 3), Err("type"));
    assert_eq!(vector_prefix(1, &[1, 2], 0, 3), Err("type"));
}

#[test]
#[cfg(target_pointer_width = "64")]
fn vector_prefix_checks_count_and_total_length_independently() {
    let short = 1usize << 31;
    let wide = 1usize << 32;
    let limit = 1usize << 40;
    for (n, cap) in [(short - 13, 4), (short, 5), (limit - 18, 6), (limit, 6)] {
        assert_eq!(prefix_for(4, n, 0, cap), Err("limit"));
    }
    for (n, cap, header) in [
        (short - 14, 4, 14),
        (short - 1, 5, 14),
        (wide - 1, 6, 14),
        (wide, 6, 18),
        (limit - 19, 6, 18),
    ] {
        let bytes = prefix_for(4, n, 0, cap).unwrap();
        assert_eq!(bytes.len(), header);
        assert_eq!(super::frame_length(&bytes), Ok(n + header));
        assert_eq!(bytes[9], if header == 18 { 0x80 } else { 0 });
        assert_eq!(&bytes[10..], &n.to_le_bytes()[..header - 10]);
    }
    assert_eq!(prefix_for(2, limit / 16, 0, 6), Err("limit"));
}

#[test]
fn borrowed_vectors_require_one_complete_decodable_body() {
    let mut random = fastrand::Rng::with_seed(320);
    for little in [true, false] {
        for tag in 0..=20 {
            for attr in [0, 1, 2, 3, 4, 5, 0x7f, 0x80, 0x84, 0x85] {
                let mut body = vec![tag, attr];
                let mut count = 9u64.to_le_bytes()[..if attr < 128 { 4 } else { 8 }].to_vec();
                if !little {
                    count.reverse();
                }
                body.extend(count);
                let start = body.len();
                body.resize(start + 9 * width(tag).unwrap_or(1) + 1, 0);
                random.fill(&mut body[start..]);
                if tag == 1 {
                    body[start..].iter_mut().for_each(|b| *b &= 1);
                }
                for len in [
                    0,
                    1,
                    start - 1,
                    start,
                    body.len() - 2,
                    body.len() - 1,
                    body.len(),
                ] {
                    let bytes = &body[..len];
                    let got = vector_payload(bytes, little);
                    let expected = matches!(
                        super::decode_message(bytes, little),
                        Ok(Ok(crate::Value::Vector(_)))
                    ) && width(tag).is_some()
                        && tag < 20;
                    assert_eq!(got.is_some(), expected, "tag {tag}, attr {attr}, len {len}");
                    if let Some((ty, data)) = got {
                        assert_eq!(ty, tag);
                        assert!(std::ptr::eq(data, &bytes[start..]));
                    }
                }
            }
        }
    }
}

#[test]
fn record_fields_require_complete_widths_and_rows() {
    for (tag, stride, range) in [
        (7, 0, 0..8),
        (7, 9, 0..8),
        (7, 8, 1..9),
        (7, 8, 0..7),
        (3, 8, 1..2),
        (20, 8, 1..5),
    ] {
        assert!(record_column(tag, &[0; 16], stride, range, true).is_none());
    }
}

#[test]
fn check_every_boolean_byte_including_the_final_partial_word() {
    let mut bytes = [1u8; 31];
    for pos in 0..bytes.len() {
        for value in 0..=u8::MAX {
            bytes[pos] = value;
            assert_eq!(column_from(1, &bytes, true).is_some(), value <= 1);
        }
        bytes[pos] = 0;
    }
}

#[test]
fn fixed_columns_preserve_endian_bits_and_reject_unaligned_lengths() {
    let mut random = fastrand::Rng::with_seed(220);
    for tag in [1, 2, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let w = width(tag).unwrap();
        for n in [0, 1, 3, 137, 8193] {
            let mut input = vec![0u8; n * w];
            random.fill(&mut input);
            if tag == 1 {
                for b in &mut input {
                    *b &= 1;
                }
            }
            for little in [true, false] {
                let mut wire = input.clone();
                if !little && tag != 2 {
                    for item in wire.chunks_exact_mut(w) {
                        item.reverse();
                    }
                }
                let c = column_from(tag, &wire, little).unwrap();
                assert_eq!(c.type_code(), i16::from(tag));
                assert_eq!(c.len(), n);
                assert_eq!(super::payload(&c).unwrap(), input);
                if n != 0 && w != 1 {
                    assert!(column_from(tag, &wire[1..], little).is_none());
                }
            }
        }
    }
    for little in [true, false] {
        assert!(column_from(1, &[1, 0, 2], little).is_none());
        for tag in [0, 3, 11, 20, 99, 255] {
            assert!(column_from(tag, &[0; 16], little).is_none());
        }
    }
}
