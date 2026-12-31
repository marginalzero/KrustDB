//! IPC frame operations borrow the input K for one call. Returned K objects own their storage.
use super::{K, alloc_k, error, from_k, guarded, items, pending, to_k, vector, width};
use krustdb_engine::codec;

unsafe fn serialize_vector(x: K, capability: u8) -> Option<K> {
    /*
     * SAFETY: b9 borrows a live K for the call. Only fixed vector types
     * store n consecutive items of the corresponding codec width.
     */
    let (tag, data) = unsafe {
        if x.is_null() || !(1..=19).contains(&(*x).t) {
            return None;
        }
        let tag = (*x).t as u8;
        let size = codec::width(tag)?;
        let n = usize::try_from((*x).n.max(0)).ok()?;
        let len = n.checked_mul(size)?;
        (tag, std::slice::from_raw_parts(items::<u8>(x), len))
    };
    let prefix = match codec::vector_prefix(tag, data, 0, capability) {
        Ok(prefix) => prefix,
        Err(text) => return Some(pending(text)),
    };
    let len = prefix.len() + data.len();
    /*
     * SAFETY: the encoder checked the total length. The new zeroed byte
     * vector has room for both slices and cannot alias the borrowed K.
     */
    unsafe {
        let result = alloc_k(4, len as i64);
        if (*result).t == 4 {
            let bytes = std::slice::from_raw_parts_mut(items(result), len);
            let (header, body) = bytes.split_at_mut(prefix.len());
            header.copy_from_slice(&prefix);
            body.copy_from_slice(data);
        }
        Some(result)
    }
}

/// Serialize to a byte vector holding a complete IPC message.
#[unsafe(export_name = "b9")]
pub unsafe extern "C" fn serialize_ipc(mode: i32, x: K) -> K {
    guarded(|| unsafe {
        if cfg!(target_endian = "little")
            && (0..8).contains(&mode)
            && let Some(result) = serialize_vector(x, mode as u8)
        {
            return result;
        }
        let value = match from_k(x) {
            Ok(value) => value,
            Err(text) => return pending(text),
        };
        if mode < 0 {
            return pending("type");
        }
        let message = match codec::encode_frame(&value, 0, (mode & 7) as u8) {
            Ok(bytes) => bytes,
            Err(text) => return pending(text),
        };
        let message = if mode >= 8 && message.len() > 2008 {
            codec::compress(&message).unwrap_or(message)
        } else {
            message
        };
        vector(4, &message)
    })
}

/// Keep the borrowed payload inside the callback, including on decode errors.
unsafe fn with_frame<R>(
    x: K,
    read: impl FnOnce(&[u8], bool, bool) -> R,
) -> Result<R, &'static str> {
    /*
     * SAFETY: the C caller supplies a live object or null. A byte vector
     * contains n consecutive bytes after its header and remains borrowed.
     */
    let bytes = unsafe {
        if x.is_null() || (*x).t != 4 {
            return Err("type");
        }
        std::slice::from_raw_parts(items::<u8>(x), (*x).n.max(0) as usize)
    };
    let (little, compressed) = codec::frame_flags(bytes)?;
    Ok(read(bytes, little, compressed))
}

#[unsafe(export_name = "okx")]
pub unsafe extern "C" fn validate_ipc_frame(x: K) -> i32 {
    unsafe {
        with_frame(x, |bytes, little, compressed| {
            let body = &bytes[8..];
            i32::from(
                !compressed
                    && (codec::vector_payload(body, little).is_some()
                        || codec::decode_message(body, little).is_ok()),
            )
        })
        .unwrap_or(0)
    }
}

/// Deserialize a byte vector made by [`serialize_ipc`].
#[unsafe(export_name = "d9")]
pub unsafe extern "C" fn deserialize_ipc(x: K) -> K {
    guarded(|| unsafe {
        with_frame(x, |bytes, little, compressed| {
            let plain;
            let body = if compressed {
                let Some(expanded) = codec::decompress(bytes) else {
                    return pending("length");
                };
                plain = expanded;
                &plain[8..]
            } else {
                &bytes[8..]
            };
            if little
                && cfg!(target_endian = "little")
                && let Some((tag, data)) = codec::vector_payload(body, little)
            {
                let t = tag as i8;
                let size = width(t);
                assert!(data.len().is_multiple_of(size));
                let result = alloc_k(t, (data.len() / size) as i64);
                if (*result).t == t {
                    /*
                     * SAFETY: the decoder validated every item. The fresh K
                     * holds exactly this many bytes, and copying as u8 allows
                     * an unaligned wire payload without borrowing it past d9.
                     */
                    std::ptr::copy_nonoverlapping(data.as_ptr(), items(result), data.len());
                }
                return result;
            }
            match codec::decode_message(body, little) {
                Ok(Ok(value)) => to_k(&value).unwrap_or_else(error),
                Ok(Err(text)) => error(&text),
                Err(_) => pending("length"),
            }
        })
        .unwrap_or_else(pending)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Owned, bytes_of, ee, payload, r1};

    fn frame(body: &[u8], little: bool) -> Vec<u8> {
        let mut bytes = vec![little.into(), 2, 0, 0];
        let len = (8 + body.len()) as u32;
        bytes.extend(if little {
            len.to_le_bytes()
        } else {
            len.to_be_bytes()
        });
        bytes.extend(body);
        bytes
    }

    #[test]
    fn serialization_preserves_capabilities_and_input_ownership() {
        for t in (1i8..=19).filter(|&t| !matches!(t, 3 | 11)) {
            for n in [0, 7, 1994, 1995] {
                unsafe {
                    let input = Owned(alloc_k(t, n));
                    (*input.0).u = 3;
                    let alias = Owned(r1(input.0));
                    let mut data = vec![0; n as usize * width(t)];
                    for (i, b) in data.iter_mut().take(17).enumerate() {
                        *b = if t == 1 {
                            (i % 2) as u8
                        } else {
                            (i * 43) as u8
                        };
                    }
                    std::ptr::copy_nonoverlapping(data.as_ptr(), items(input.0), data.len());
                    let value = from_k(input.0).unwrap();
                    for mode in -1..=15 {
                        let got = Owned(serialize_ipc(mode, alias.0));
                        assert_eq!((*input.0).r, 1);
                        assert_eq!((*input.0).u, 3);
                        let expected = codec::encode_frame(&value, 0, (mode & 7) as u8);
                        if mode < 0 || expected.is_err() {
                            assert!(got.0.is_null());
                            let error = Owned(ee(got.0));
                            assert_eq!(bytes_of(payload(error.0)), b"type");
                            continue;
                        }
                        let plain = expected.unwrap();
                        let compressed = (mode >= 8 && plain.len() > 2008)
                            .then(|| codec::compress(&plain))
                            .flatten();
                        let want = compressed.unwrap_or(plain);
                        assert!(!got.0.is_null());
                        assert_ne!(got.0, input.0);
                        let result = &*got.0;
                        assert_eq!((result.t, result.r, result.n), (4, 0, want.len() as i64));
                        assert_eq!(
                            std::slice::from_raw_parts(items::<u8>(got.0), want.len()),
                            want
                        );
                        items::<u8>(got.0).write_bytes(0xff, want.len());
                    }
                    assert_eq!(
                        std::slice::from_raw_parts(items::<u8>(input.0), data.len()),
                        data
                    );
                }
            }
        }
        unsafe {
            let bad = Owned(vector(1, &[1u8, 0, 2]));
            for mode in [0, 3, 5, 6, 8] {
                let result = serialize_ipc(mode, bad.0);
                assert!(result.is_null());
                let error = Owned(ee(result));
                assert_eq!(bytes_of(payload(error.0)), b"type");
            }
        }
    }

    #[test]
    fn fixed_frames_return_independent_native_values() {
        for t in (1i8..=19).filter(|&t| !matches!(t, 3 | 11)) {
            for little in [true, false] {
                for (n, attr) in [(0usize, 0), (1, 1), (17, 0x84), (4097, 2)] {
                    let mut data = vec![0; n * width(t)];
                    for (i, b) in data.iter_mut().take(100).enumerate() {
                        *b = (i.wrapping_mul(47) as u8) & if t == 1 { 1 } else { 255 };
                    }
                    let mut body = vec![t as u8, attr];
                    let mut count =
                        (n as u64).to_le_bytes()[..if attr < 128 { 4 } else { 8 }].to_vec();
                    if !little {
                        count.reverse();
                    }
                    body.extend(count);
                    for item in data.chunks_exact(width(t)) {
                        if !little && t != 2 {
                            body.extend(item.iter().rev());
                        } else {
                            body.extend(item);
                        }
                    }
                    let plain = frame(&body, little);
                    for bytes in std::iter::once(&plain).chain(codec::compress(&plain).iter()) {
                        unsafe {
                            let input = Owned(vector(4, bytes));
                            let alias = Owned(r1(input.0));
                            assert_eq!(validate_ipc_frame(input.0), i32::from(bytes[2] == 0));
                            let result = Owned(deserialize_ipc(alias.0));
                            assert!(!result.0.is_null());
                            let k = &*result.0;
                            assert_eq!((k.t, k.u, k.r, k.n), (t, 0, 0, n as i64));
                            assert_eq!((*input.0).r, 1);
                            assert_eq!(
                                std::slice::from_raw_parts(items::<u8>(input.0), bytes.len()),
                                bytes
                            );
                            items::<u8>(input.0).write_bytes(0xff, bytes.len());
                            drop((alias, input));
                            assert_eq!(
                                std::slice::from_raw_parts(items::<u8>(result.0), data.len()),
                                data
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fixed_frames_reject_bad_items_attributes_and_lengths() {
        for body in [
            &[1, 0, 1, 0, 0, 0, 2][..],
            &[1, 0, 9, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 255],
            &[4, 5, 1, 0, 0, 0, 0],
            &[7, 0, 0, 0, 0, 0, 0],
            &[2, 0, 1, 0, 0, 0, 0],
            &[5, 128, 0, 0, 0, 0, 0, 1, 0, 0],
            &[20, 0, 0, 0, 0, 0],
        ] {
            unsafe {
                let input = Owned(vector(4, &frame(body, true)));
                assert_eq!(validate_ipc_frame(input.0), 0);
                let result = deserialize_ipc(input.0);
                assert!(result.is_null());
                let error = Owned(ee(result));
                assert_eq!(bytes_of(payload(error.0)), b"length");
            }
        }
    }
}
